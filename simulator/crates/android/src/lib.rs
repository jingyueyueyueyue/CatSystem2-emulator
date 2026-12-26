//! Android C ABI. The engine thread owns each player. The Surface thread
//! consumes immutable completed frames and owns Vulkan/EGL presentation.
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicU64, Ordering}};
use std::time::Instant;
use cs2_player_core::{HeadlessPlayer, HostFrameTiming, HostImageImportRequest, HostPerfDetails, HostPresentationFrame};
use cs2_runtime::{InputEvent, InputKey};
use cs2_runtime::message_object::MessageTextInputEvent;
use cs2_runtime::resource_router::GameLanguage;
mod ffi_contract;
mod wire_schema;

/// Checked before any shared pointer crosses the ABI. Covers phase order and
/// actual Rust/C shared structure sizes, alignment, field offsets and types.
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_abi_signature() -> u64 {
    (cs2_player_core::HOST_ABI_SIGNATURE ^ ffi_contract::EXPORTS).rotate_left(17) ^ ffi_contract::WIRE
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_wire_signature() -> u64 { ffi_contract::WIRE }

#[derive(Default)]
struct Sessions {
    players: BTreeMap<u64, HeadlessPlayer>,
    mailboxes: BTreeMap<u64, SessionMailbox>,
    published_frames: BTreeMap<u64, Arc<PresentationFrame>>,
    story_traces: BTreeMap<u64, StoryTrace>,
    error: CString,
    diagnostic: CString,
    perf_details: CString,
    clipboard: CString,
    clipboard_units: Vec<u16>,
    message_lists: Vec<u8>,
    message_revisions: BTreeMap<u64, (u64, Vec<(u32, bool)>)>,
    scene_tools: Vec<u8>,
    scene_revisions: BTreeMap<u64, (u64, Vec<(u32, u32, bool)>)>,
    system_open: Vec<u8>,
    tweet: Vec<u8>,
    dialog: Vec<u8>,
    window_ui: Vec<u8>,
    image_import_ui: BTreeMap<u64, HostImageImportRequest>,
    frame_retries: BTreeMap<u64, FrameRetries>,
}

#[derive(Default)]
struct FrameRetries {
    total: usize,
    last_progress: usize,
    ordinary: Vec<(u32, usize, u64)>,
    reported: bool,
}

impl FrameRetries {
    fn stalled(&mut self, ordinary: impl Iterator<Item = (u32, usize, u64)>, driver_yielded: bool) -> bool {
        if self.reported { return false; }
        self.total += 1;
        let current: Vec<_> = ordinary.collect();
        if current != self.ordinary || driver_yielded {
            self.ordinary = current;
            self.last_progress = self.total;
        }
        let stalled = self.total >= 4096 || self.total - self.last_progress >= 128;
        self.reported = stalled;
        stalled
    }
}

#[cfg(test)]
#[test]
fn frame_retries_allow_progress_and_report_once() {
    let mut state = FrameRetries::default();
    for _ in 0..300 { assert!(!state.stalled(std::iter::empty(), true)); }
    for index in 0..300 { assert!(!state.stalled([(1, index, 0)].into_iter(), false)); }
    for _ in 0..127 { assert!(!state.stalled([(1, 299, 0)].into_iter(), false)); }
    assert!(state.stalled([(1, 299, 0)].into_iter(), false));
    assert!(!state.stalled(std::iter::empty(), false));

    let mut state = FrameRetries::default();
    for _ in 0..4095 { assert!(!state.stalled(std::iter::empty(), true)); }
    assert!(state.stalled(std::iter::empty(), true));
}

const FRAME_CHANGED: i32 = 1;
const FRAME_UNCHANGED: i32 = 4;
const FRAME_MOVIE: i32 = 5;
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

struct PresentationFrame {
    id: u64,
    revision: u64,
    device_revision: Option<u64>,
    frame: HostPresentationFrame,
}

impl PresentationFrame {
    fn matches_current_device(&self) -> bool {
        #[cfg(target_os = "android")]
        { self.frame.has_current_android_device() }
        #[cfg(not(target_os = "android"))]
        { true }
    }

    fn matches_player(&self, player: &HeadlessPlayer) -> bool {
        // Publish backend changes even if the visible frame is unchanged. The
        // presentation thread can then release the retired device and surface.
        if !self.matches_current_device() { return false; }
        match (self.device_revision, player.host_device_frame_revision()) {
            (Some(previous), Some(current)) => previous == current,
            (None, None) => {
                self.frame.size() == player.logical_size()
                    && self.frame.content_revision() == player.host_frame_revision()
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum PresentationPolicy {
    #[default]
    Latest,
    BoundedFifo1,
}

#[derive(Default)]
struct FrameOutput {
    // The latest frame remains available for retry and Surface reconstruction.
    // In FIFO mode, older is its single earlier, unacquired predecessor.
    latest: Option<Arc<PresentationFrame>>,
    older: Option<Arc<PresentationFrame>>,
    acquired_revision: u64,
    inputs: VecDeque<(u64, u64)>,
}

impl FrameOutput {
    fn fifo_compatible(previous: &PresentationFrame, next: &PresentationFrame) -> bool {
        !previous.frame.needs_presentation_acknowledgement()
            && !next.frame.needs_presentation_acknowledgement()
            && previous.frame.size() == next.frame.size()
            && previous.device_revision.is_some() == next.device_revision.is_some()
            && match (previous.device_revision, next.device_revision) {
                (Some(old), Some(new)) => old != new,
                _ => previous.frame.content_revision() != next.frame.content_revision(),
            }
            && previous.matches_current_device()
    }

    fn publish(&mut self, frame: Arc<PresentationFrame>, policy: PresentationPolicy) -> [Option<Arc<PresentationFrame>>; 2] {
        let preserve_order = policy == PresentationPolicy::BoundedFifo1
            && self.inputs.is_empty()
            && self.latest.as_ref().is_some_and(|previous| Self::fifo_compatible(previous, frame.as_ref()));
        let previous = self.latest.replace(frame);
        if !preserve_order {
            return [self.older.take(), previous];
        }
        // Retain one unacquired predecessor and the newest successor. Once
        // both slots are occupied, only the successor is coalesced.
        if self.older.is_none() && previous.as_ref().is_some_and(|frame| frame.revision > self.acquired_revision) {
            self.older = previous;
            return [None, None];
        }
        [None, previous]
    }

    fn acquire(&mut self) -> Option<Arc<PresentationFrame>> {
        let frame = self.older.take().or_else(|| self.latest.clone())?;
        self.acquired_revision = frame.revision;
        Some(frame)
    }
}

fn presentation_fifo_enabled() -> bool {
    #[cfg(target_os = "android")]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            unsafe extern "C" { fn __system_property_get(name: *const c_char, value: *mut c_char) -> i32; }
            let mut value = [0u8; 92];
            let length = unsafe { __system_property_get(c"debug.cs2.present_fifo".as_ptr(), value.as_mut_ptr().cast()) };
            length == 1 && value[0] == b'1'
        })
    }
    #[cfg(not(target_os = "android"))]
    { false }
}

fn requested_presentation_policy(fast_forward: bool) -> PresentationPolicy {
    if presentation_fifo_enabled() && !fast_forward {
        PresentationPolicy::BoundedFifo1
    } else {
        PresentationPolicy::Latest
    }
}

const STORY_HEARTBEAT_FRAMES: u64 = 30;
const STORY_SCENE_LIMIT: usize = 256;

#[derive(Default)]
struct StoryTrace {
    session: u64,
    seq: u64,
    last_frame: u64,
    state: &'static str,
    scene: String,
    group: i32,
    record: i32,
    row: CString,
}

impl StoryTrace {
    fn new(session: u64) -> Self {
        Self { session, ..Self::default() }
    }

    fn observe(&mut self, snapshot: (u64, &'static str, &str, i32, i32)) -> Option<&CStr> {
        let (frame, state, scene, group, record) = snapshot;
        let state = match state {
            "page" | "choice" | "active" | "ended" => state,
            _ => "unknown",
        };
        let scene = if !scene.is_empty() && scene.len() <= STORY_SCENE_LIMIT
            && scene.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)) {
            scene
        } else {
            "-"
        };
        if (state, scene, group, record) != (self.state, self.scene.as_str(), self.group, self.record) {
            self.seq = self.seq.checked_add(1)?;
            self.state = state;
            self.scene.clear();
            self.scene.push_str(scene);
            self.group = group;
            self.record = record;
        } else {
            self.last_frame = self.last_frame.min(frame);
            if frame - self.last_frame < STORY_HEARTBEAT_FRAMES { return None; }
        }
        self.last_frame = frame;
        self.row = CString::new(format!(
            "v1 session={} seq={} frame={frame} state={state} scene={scene} group={group} record={record}",
            self.session, self.seq,
        )).ok()?;
        Some(&self.row)
    }
}

struct PendingInput {
    kind: u32,
    a: i32,
    b: i32,
    input_id: u64,
    input_mono_us: u64,
    event_to_ui_ms: i64,
    enqueued: Instant,
}

struct ConsumedInput {
    input_id: u64,
    input_mono_us: u64,
    event_to_ui_ms: i64,
    ui_to_worker_us: u64,
}

#[derive(Default)]
struct Mailbox {
    pending: VecDeque<PendingInput>,
    drained: VecDeque<PendingInput>,
    consumed: VecDeque<ConsumedInput>,
    photon_pending: VecDeque<(u64, u64)>,
    output: FrameOutput,
}

type SharedMailbox = Mutex<Option<Mailbox>>;

// The registry only resolves opaque ABI handles for the UI and Surface
// threads. The engine session owns queues and controls their lifetime.
static LIVE_MAILBOXES: Mutex<BTreeMap<u64, Weak<SharedMailbox>>> = Mutex::new(BTreeMap::new());

struct SessionMailbox {
    id: u64,
    shared: Arc<SharedMailbox>,
}

impl SessionMailbox {
    fn register(id: u64) -> Result<Self, String> {
        let shared = Arc::new(Mutex::new(Some(Mailbox::default())));
        LIVE_MAILBOXES.lock().map_err(|_| "Android session registry is poisoned")?
            .insert(id, Arc::downgrade(&shared));
        Ok(Self { id, shared })
    }

    fn with<T>(&self, operation: impl FnOnce(&mut Mailbox) -> T) -> Result<T, String> {
        let mut state = self.shared.lock().map_err(|_| "Android session mailbox is poisoned")?;
        state.as_mut().map(operation).ok_or_else(|| "Android session is closed".into())
    }

    fn discard_older_presentation(&self) {
        if presentation_fifo_enabled() {
            drop(self.with(|mailbox| mailbox.output.older.take()));
        }
    }

    fn resolve_inputs_without_present(&self, reason: &str) {
        if let Ok(inputs) = self.with(|mailbox| std::mem::take(&mut mailbox.photon_pending)) {
            report_unresolved_inputs(self.id, inputs, reason);
        }
    }
}

impl Drop for SessionMailbox {
    fn drop(&mut self) {
        if let Ok(mut registry) = LIVE_MAILBOXES.lock() {
            registry.remove(&self.id);
        }
        // A producer may already have upgraded the weak handle. Taking the
        // state makes that producer observe closure under the mailbox lock.
        let state = self.shared.lock().ok().and_then(|mut state| state.take());
        if let Some(state) = state {
            report_unresolved_inputs(self.id, state.photon_pending, "close");
            report_unresolved_inputs(self.id, state.output.inputs, "close");
        }
    }
}

fn lookup_mailbox(id: u64) -> Option<Arc<SharedMailbox>> {
    LIVE_MAILBOXES.lock().ok()?.get(&id)?.upgrade()
}

#[cfg(target_os = "android")]
fn input_report(message: &str) {
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(priority: std::ffi::c_int, tag: *const c_char, text: *const c_char) -> std::ffi::c_int;
    }
    if let Ok(message) = CString::new(message) {
        unsafe { __android_log_write(4, c"CS2Perf".as_ptr(), message.as_ptr()); }
    }
}

#[cfg(not(target_os = "android"))]
fn input_report(_message: &str) {}

thread_local! {
    static SESSIONS: RefCell<Sessions> = RefCell::new(Sessions::default());
    static PRESENTATION_FRAME: RefCell<Option<(Arc<PresentationFrame>, VecDeque<(u64, u64)>)>> = const { RefCell::new(None) };
}

fn call<T: Copy>(failure: T, operation: impl FnOnce(&mut Sessions) -> Result<T, String>) -> T {
    SESSIONS.with(|sessions| {
        let mut sessions = sessions.borrow_mut();
        match catch_unwind(AssertUnwindSafe(|| operation(&mut sessions))) {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                sessions.error = CString::new(error.replace('\0', " ")).unwrap_or_default();
                failure
            }
            Err(payload) => {
                let message = payload.downcast_ref::<String>().map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic payload");
                sessions.error = CString::new(format!("Android player operation panicked: {message}").replace('\0', " "))
                    .unwrap_or_default();
                failure
            }
        }
    })
}

fn runtime_diagnostic(id: u64, player: &HeadlessPlayer, error: bool) -> String {
    use std::fmt::Write;

    let events = player.events();
    let mut output = String::new();
    let mut important: Vec<_> = events.iter().rev().filter(|event| {
        event.kind == "save-slot-read" || error && event.kind.ends_with("-error")
    }).take(8).collect();
    important.reverse();
    for event in &important {
        let detail: String = event.detail.chars().take(400).collect();
        let _ = writeln!(output, "event frame={} {} {detail}", event.frame, event.kind);
    }
    let _ = write!(output, "session={id} {}", player.host_runtime_diagnostic());
    if error {
        for event in events.iter().rev().take(20).rev()
            .filter(|event| !important.iter().any(|other| std::ptr::eq(*event, *other)))
        {
            let detail: String = event.detail.chars().take(400).collect();
            let _ = writeln!(output, "event frame={} {} {detail}", event.frame, event.kind);
        }
    }
    output
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_diagnostic(id: u64) -> *const c_char {
    call(std::ptr::null(), |sessions| {
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        sessions.diagnostic = CString::new(runtime_diagnostic(id, player, false).replace('\0', " "))
            .unwrap_or_default();
        Ok(sessions.diagnostic.as_ptr())
    })
}

unsafe fn path(value: *const c_char) -> Result<String, String> {
    if value.is_null() { return Err("Android path is null".into()); }
    unsafe { CStr::from_ptr(value) }.to_str().map(str::to_owned)
        .map_err(|_| "Android path is not UTF-8".into())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_open(game: *const c_char, saves: *const c_char, story: i32) -> u64 {
    unsafe { open_game(game, saves, story, GameLanguage::Automatic, 0) }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_tick_delay_ns(id: u64, reset: i32) -> i64 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        Ok(player.host_tick_delay(reset != 0).as_nanos() as i64)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_retry_delay(id: u64) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        Ok(player.host_frame_retry_delay_ms() as i32)
    })
}

unsafe fn open_game(game: *const c_char, saves: *const c_char, story: i32, language: GameLanguage,
    available_memory: u64,
) -> u64 {
    call(0, |sessions| {
        let game = unsafe { path(game)? };
        let saves = unsafe { path(saves)? };
        let mut player = HeadlessPlayer::open_with_android_memory(&game, &saves, language, available_memory)
            .map_err(|error| format!("Open game: {error:#}"))?;
        player.disable_script_evidence_capture();
        player.enable_host_window_requests();
        player.enable_host_image_import();
        player.initialize_general_window_host(1).map_err(|error| format!("Window configuration: {error:#}"))?;
        // Java schedules completed logical ticks at 60 Hz; budget retries
        // continue the same tick and do not count as another input update.
        player.set_host_input_update_rate(60);
        player.set_host_iteration_work_budget(Some(std::time::Duration::from_millis(4)));
        player.enable_host_async_images();
        player.enable_host_async_saves();
        player.enable_host_emote_pose_jobs();
        player.configure_host_scene_render_jobs().map_err(|error| format!("Render worker: {error:#}"))?;
        player.enable_host_system_open_queue();
        player.enable_host_tweet_queue();
        player.enable_host_dialog_queue();
        #[cfg(feature = "diagnostics")]
        if story != 0 {
            player.enable_host_story_trace();
        }
        player.load_startup().map_err(|error| format!("Load startup: {error:#}"))?;
        player.enable_host_tick_pacing();
        let id = NEXT_SESSION.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "Android session ids exhausted")?;
        for note in player.log().iter().filter(|note| note.starts_with("font_prewarm ")
            || note.starts_with("fast_forward_policy "))
        {
            input_report(&format!("{note} session={id}"));
        }
        sessions.mailboxes.insert(id, SessionMailbox::register(id)?);
        sessions.players.insert(id, player);
        if story != 0 {
            sessions.story_traces.insert(id, StoryTrace::new(id));
        }
        Ok(id)
    })
}

/// Reads a device timestamp from the engine thread. Both outputs must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_gpu_timing(sequence: *mut u64, elapsed_ns: *mut u64) -> i32 {
    if sequence.is_null() || elapsed_ns.is_null() { return 0; }
    let Some((next_sequence, ns)) = HeadlessPlayer::latest_host_gpu_timing() else { return 0; };
    unsafe {
        sequence.write(next_sequence);
        elapsed_ns.write(ns);
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_open_profiled_v4(
    game: *const c_char, saves: *const c_char, story: i32, language: i32, timing: *mut HostFrameTiming,
) -> u64 {
    unsafe { cs2_android_open_profiled_v5(game, saves, story, language, timing, 0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_open_profiled_v5(
    game: *const c_char, saves: *const c_char, story: i32, language: i32, timing: *mut HostFrameTiming,
    available_memory: u64,
) -> u64 {
    let language = match language {
        1 => GameLanguage::Japanese,
        2 => GameLanguage::Localized,
        _ => GameLanguage::Automatic,
    };
    let open = || unsafe { open_game(game, saves, story, language, available_memory) };
    if let Some(timing) = unsafe { timing.as_mut() } {
        let (id, sample) = HostFrameTiming::capture(open);
        *timing = sample;
        id
    } else {
        open()
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_close(id: u64) -> i32 {
    call(-1, |sessions| {
        let mut player = sessions.players.remove(&id).ok_or("Android session is absent")?;
        sessions.mailboxes.remove(&id);
        sessions.image_import_ui.remove(&id);
        player.cancel_host_image_imports();
        player.cancel_host_tweet_requests();
        let saved = player.persist_host_configuration();
        sessions.frame_retries.remove(&id);
        sessions.published_frames.remove(&id);
        sessions.story_traces.remove(&id);
        sessions.message_revisions.remove(&id);
        sessions.scene_revisions.remove(&id);
        saved.map(|()| 0).map_err(|error| format!("Save game settings: {error:#}"))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_trim_memory(id: u64, severe: i32) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        player.trim_resource_caches(severe != 0);
        Ok(0)
    })
}

/// Changed message-list views as bounded little-endian records:
/// view_count; [task, visible, row_count; [input, name_len, UTF8, text_len, UTF8]].
/// Returned storage stays valid until the next call on this engine thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_message_lists(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Message-list output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        let revision = player.message_list_revision();
        if sessions.message_revisions.get(&id).is_some_and(|state| state.0 == revision) {
            return Ok(0);
        }
        let views = player.message_list_snapshots();
        if views.len() > wire_schema::MAX_VIEWS { return Err("Too many message-list views".into()); }
        let signature = views.clone().map(|view| (view.task, view.visible));
        if !views.clone().any(|view| view.visible)
            && let Some(state) = sessions.message_revisions.get_mut(&id)
            && state.1.iter().copied().eq(signature.clone())
        {
            state.0 = revision;
            return Ok(0);
        }
        let visibility = signature.collect();
        let mut bytes = Vec::new();
        append_message_bytes(&mut bytes, &(views.len() as u32).to_le_bytes())?;
        for view in views {
            if !view.visible {
                for word in [view.task, 0u32, 0u32] {
                    append_message_bytes(&mut bytes, &word.to_le_bytes())?;
                }
                continue;
            }
            if view.rows.len() > wire_schema::MAX_MESSAGE_ROWS { return Err("Too many message-list rows".into()); }
            for word in [view.task, u32::from(view.visible), view.rows.len() as u32] {
                append_message_bytes(&mut bytes, &word.to_le_bytes())?;
            }
            for row in view.rows {
                append_inspector_row(&mut bytes, row.input,
                    &view.encoding.decode(&row.name), &view.encoding.decode(&row.message))?;
            }
        }
        sessions.message_lists = bytes;
        sessions.message_revisions.insert(id, (revision, visibility));
        unsafe {
            *output = sessions.message_lists.as_ptr();
            *length = sessions.message_lists.len();
        }
        Ok(1)
    })
}

fn append_message_bytes(bytes: &mut Vec<u8>, value: &[u8]) -> Result<(), String> {
    let length = bytes.len().checked_add(value.len()).filter(|&length| length <= wire_schema::MAX_PAYLOAD_BYTES)
        .ok_or("Android message-list snapshot exceeds 64 MiB")?;
    bytes.try_reserve(length - bytes.len()).map_err(|_| "Android message-list allocation failed")?;
    bytes.extend_from_slice(value);
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_scene_tools(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Scene-tool output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        let revision = player.scene_tool_revision();
        if sessions.scene_revisions.get(&id).is_some_and(|state| state.0 == revision) {
            return Ok(0);
        }
        let views = player.scene_tool_snapshots();
        if views.len() > wire_schema::MAX_VIEWS { return Err("Too many scene-tool views".into()); }
        if views.clone().any(|view| !matches!(view.kind, 32 | 33)) {
            return Err("Unknown scene-tool kind".into());
        }
        let signature = views.clone().map(|view| (view.task, view.kind, view.visible));
        if !views.clone().any(|view| view.visible)
            && let Some(state) = sessions.scene_revisions.get_mut(&id)
            && state.1.iter().copied().eq(signature.clone())
        {
            state.0 = revision;
            return Ok(0);
        }
        let visibility = signature.collect();
        let mut bytes = Vec::new();
        append_message_bytes(&mut bytes, &(views.len() as u32).to_le_bytes())?;
        for view in views {
            if !view.visible {
                for word in [view.task, view.kind, 0u32, 0u32] {
                    append_message_bytes(&mut bytes, &word.to_le_bytes())?;
                }
                continue;
            }
            let row_count = if view.kind == 33 { Some(view.scenes.len()) }
                else { view.records.len().checked_add(view.variables.len())
                    .and_then(|count| count.checked_add(view.log.len())).and_then(|count| count.checked_add(1)) }
                .filter(|&count| count <= wire_schema::MAX_SCENE_ROWS).ok_or("Too many scene-tool rows")?;
            for word in [view.task, view.kind, u32::from(view.visible), row_count as u32] {
                append_message_bytes(&mut bytes, &word.to_le_bytes())?;
            }
            if view.kind == 33 {
                for scene in view.scenes {
                    append_inspector_row(&mut bytes, scene.line, &view.encoding.decode(&scene.group),
                        &format!("{} | {} | {}", view.encoding.decode(&scene.title),
                            view.encoding.decode(&scene.scene), scene.value as i32))?;
                }
            } else {
                for (index, record) in view.records.iter().enumerate() {
                    let mut text = view.encoding.decode(&record.name);
                    for offset in (0x108..0x160).step_by(4) {
                        let value = record.word(offset).ok_or("Scene-tool record lost its fixed fields")?;
                        text.push_str(&format!(" [{offset:03x}]={value:08x}"));
                    }
                    append_inspector_row(&mut bytes, index as u32,
                        &view.encoding.decode(&record.label), &text)?;
                }
                for (index, &value) in view.variables.iter().enumerate() {
                    append_inspector_row(&mut bytes, 1_000_000 + index as u32, "variable",
                        &format!("{index}: {} (0x{value:08x})", value as i32))?;
                }
                for (index, text) in view.log.iter().enumerate() {
                    append_inspector_row(&mut bytes, 2_000_000 + index as u32, "log",
                        &view.encoding.decode(text))?;
                }
                append_inspector_row(&mut bytes, 3_000_000, "stack",
                    &format!("offset={} (0x{:08x})", view.stack_offset, view.stack_offset))?;
            }
        }
        sessions.scene_tools = bytes;
        sessions.scene_revisions.insert(id, (revision, visibility));
        unsafe { *output = sessions.scene_tools.as_ptr(); *length = sessions.scene_tools.len(); }
        Ok(1)
    })
}

fn append_inspector_row(bytes: &mut Vec<u8>, id: u32, name: &str, text: &str) -> Result<(), String> {
    append_message_bytes(bytes, &id.to_le_bytes())?;
    for value in [name, text] {
        append_message_bytes(bytes, &(value.len() as u32).to_le_bytes())?;
        append_message_bytes(bytes, value.as_bytes())?;
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_scene_tool_action(
    id: u64, task: u32, operation: u32, parameter: u32, value: u32,
) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        match operation {
            0 => player.select_scene_list_entry(task, parameter),
            1 if parameter <= 1 => player.set_scene_tool_visible(task, parameter != 0),
            2 => player.set_scene_debug_variable(task, parameter, value),
            _ => return Err("Unknown scene-tool UI action".into()),
        }.map_err(|cause| format!("Scene tool: {cause:#}"))?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_tweet(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Tweet output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        sessions.tweet.fill(0); sessions.tweet.clear();
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(bytes) = player.take_host_tweet_request() else { return Ok(0); };
        sessions.tweet = bytes;
        unsafe { *output = sessions.tweet.as_ptr(); *length = sessions.tweet.len(); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_tweet_cancel(id: u64) -> i32 {
    call(-1, |sessions| {
        sessions.players.get_mut(&id).ok_or("Android session is absent")?.cancel_host_tweet_requests();
        sessions.tweet.fill(0); sessions.tweet.clear();
        Ok(0)
    })
}

/// Stateless text conversion/count for editor feedback, independent of Sessions.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_tweet_count(
    body: *const u8, body_length: usize, suffix: *const u8, suffix_length: usize,
) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<i32, String> {
        if body.is_null() || suffix.is_null() || body_length > 4092 || suffix_length > 4092 {
            return Err("Invalid Tweet count input".into());
        }
        let body = std::str::from_utf8(unsafe { std::slice::from_raw_parts(body, body_length) }).map_err(|_| "Invalid UTF8")?;
        let suffix = std::str::from_utf8(unsafe { std::slice::from_raw_parts(suffix, suffix_length) }).map_err(|_| "Invalid UTF8")?;
        let count = cs2_player_core::tweet_character_count(body, suffix).map_err(|cause| cause.to_string())?;
        i32::try_from(count).map_err(|_| "Tweet count overflow".into())
    }));
    match result { Ok(Ok(count)) => count, _ => -1 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_tweet_result(
    id: u64, request: u64, outcome: u32, value: u32, bytes: *const u8, length: usize,
) -> i32 {
    call(-1, |sessions| {
        if length > 1024*1024 || (bytes.is_null() && length != 0) { return Err("Invalid Tweet receipt storage".into()); }
        let bytes = if length == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec() };
        sessions.players.get_mut(&id).ok_or("Android session is absent")?
            .complete_host_tweet_request(request, outcome, value, bytes).map_err(|cause| cause.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_system_open(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("System-open output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(pending) = player.take_host_system_open_request() else { return Ok(0); };
        let request = pending.request;
        let mut bytes = Vec::new();
        append_message_bytes(&mut bytes, &pending.id.to_le_bytes())?;
        for text in [
            request.encoding.decode(&request.target),
            request.encoding.decode(&request.parameters),
            request.encoding.decode(&request.directory),
            pending.game_root.to_str().ok_or("System-open game root is not UTF-8")?.to_owned(),
        ] {
            append_message_bytes(&mut bytes, &(text.len() as u32).to_le_bytes())?;
            append_message_bytes(&mut bytes, text.as_bytes())?;
        }
        sessions.system_open = bytes;
        unsafe { *output = sessions.system_open.as_ptr(); *length = sessions.system_open.len(); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_system_open_result(
    id: u64, request: u64, error: *const u8, length: usize,
) -> i32 {
    call(-1, |sessions| {
        let result = if error.is_null() { Ok(()) } else {
            if length > 32768 { return Err("System-open diagnostic exceeds 32 KiB".into()); }
            Err(std::str::from_utf8(unsafe { std::slice::from_raw_parts(error, length) })
                .map_err(|_| "System-open diagnostic is not UTF-8")?.to_owned())
        };
        sessions.players.get_mut(&id).ok_or("Android session is absent")?
            .complete_host_system_open(request, result).map_err(|cause| cause.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_dialog(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Dialog output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(request) = player.take_host_dialog_request() else { return Ok(0); };
        let mut bytes = Vec::new();
        append_message_bytes(&mut bytes, &request.id.to_le_bytes())?;
        for text in [request.title, request.text] {
            append_message_bytes(&mut bytes, &(text.len() as u32).to_le_bytes())?;
            append_message_bytes(&mut bytes, text.as_bytes())?;
        }
        sessions.dialog = bytes;
        unsafe { *output = sessions.dialog.as_ptr(); *length = sessions.dialog.len(); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_dialog_result(id: u64, request: u64, shown: i32) -> i32 {
    call(-1, |sessions| {
        if !(0..=1).contains(&shown) { return Err("Dialog result must be Boolean".into()); }
        sessions.players.get_mut(&id).ok_or("Android session is absent")?
            .complete_host_dialog(request, if shown != 0 { Ok(()) } else {
                Err("Android dialog could not be displayed".into())
            }).map_err(|cause| cause.to_string())?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_message_list_action(
    id: u64, task: u32, operation: u32, value: u32,
) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        match operation {
            0 => player.select_message_list_input(task, value),
            1 if value <= 1 => player.set_message_list_visible(task, value != 0),
            _ => return Err("Unknown message-list UI action".into()),
        }.map_err(|error| format!("Message list: {error:#}"))?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_enqueue_input(
    id: u64, kind: u32, a: i32, b: i32, input_mono_us: u64, event_to_ui_ms: i64, input_id: u64,
) -> i32 {
    if !matches!(kind, 0..=2) { return -1; }
    let Some(shared) = lookup_mailbox(id) else { return -1 };
    let Ok(mut state) = shared.lock() else { return -1 };
    let Some(mailbox) = state.as_mut() else { return -1 };
    let pending = &mut mailbox.pending;
    if kind == 0 && let Some(last) = pending.back_mut() && last.kind == 0 {
        last.a = a;
        last.b = b;
        last.enqueued = Instant::now();
        return 0;
    }
    if pending.len() >= 4096 {
        return if kind == 0 { 0 } else { -2 };
    }
    pending.push_back(PendingInput {
        kind, a, b, input_id, input_mono_us, event_to_ui_ms, enqueued: Instant::now(),
    });
    0
}

fn drain_pending_input(mailbox: &SessionMailbox, player: &mut HeadlessPlayer) -> Result<(), String> {
    let mut events = mailbox.with(|state| {
        if state.pending.is_empty() {
            return VecDeque::new();
        }
        std::mem::swap(&mut state.pending, &mut state.drained);
        std::mem::take(&mut state.drained)
    })?;
    if events.is_empty() { return Ok(()); }
    let result = (|| {
        while let Some(event) = events.pop_front() {
            apply_input(player, event.kind, event.a, event.b)?;
            if event.kind == 1 && event.a == 0 && event.input_mono_us != 0 {
                let overflow = mailbox.with(|state| {
                    if state.consumed.len() == 64 { state.consumed.pop_front(); }
                    state.consumed.push_back(ConsumedInput {
                        input_id: event.input_id,
                        input_mono_us: event.input_mono_us,
                        event_to_ui_ms: event.event_to_ui_ms,
                        ui_to_worker_us: event.enqueued.elapsed().as_micros().min(u64::MAX as u128) as u64,
                    });
                    let overflow = if state.photon_pending.len() == 64 {
                        state.photon_pending.pop_front()
                    } else {
                        None
                    };
                    state.photon_pending.push_back((event.input_id, event.input_mono_us));
                    overflow
                })?;
                report_unresolved_inputs(mailbox.id, overflow, "queue_overflow");
            }
        }
        Ok(())
    })();
    events.clear();
    mailbox.with(|state| state.drained = events)?;
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_take_consumed_input(
    id: u64, input_id: *mut u64, input_mono_us: *mut u64, event_to_ui_ms: *mut i64, ui_to_worker_us: *mut u64,
) -> i32 {
    if input_id.is_null() || input_mono_us.is_null() || event_to_ui_ms.is_null() || ui_to_worker_us.is_null() { return -1 }
    let event = SESSIONS.with_borrow(|sessions| {
        sessions.mailboxes.get(&id).and_then(|mailbox| mailbox.with(|state| state.consumed.pop_front()).ok())
    });
    let Some(event) = event else { return -1 };
    let Some(event) = event else { return 0 };
    unsafe {
        *input_id = event.input_id;
        *input_mono_us = event.input_mono_us;
        *event_to_ui_ms = event.event_to_ui_ms;
        *ui_to_worker_us = event.ui_to_worker_us;
    }
    1
}

/// The optional story row is borrowed from the session; consume it before the next native call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_step_profiled_v4(
    id: u64, budget: u32, timing: *mut HostFrameTiming, story_row: *mut *const c_char,
    frame: u64, step_call: u64, detail_rows: *mut *const c_char,
) -> i32 {
    let story_row = unsafe { story_row.as_mut() }.map(|output| {
        *output = std::ptr::null();
        output
    });
    let detail_rows = unsafe { detail_rows.as_mut() }.map(|output| {
        *output = std::ptr::null();
        output
    });
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let mailbox = sessions.mailboxes.get(&id).ok_or("Android session mailbox is absent")?;
        drain_pending_input(mailbox, player)?;
        let step = if let Some(timing) = unsafe { timing.as_mut() } {
            let mut advance = || HostFrameTiming::capture(|| player.advance_host_frame_with_retries(budget as usize));
            let (result, sample) = if let Some(output) = detail_rows {
                let (step, detail) = HostPerfDetails::capture(frame == 1 || frame % 60 == 0, advance);
                let rows = detail.rows(id, frame, step_call);
                if !rows.is_empty() {
                    sessions.perf_details = CString::new(rows).unwrap_or_default();
                    *output = sessions.perf_details.as_ptr();
                }
                step
            } else {
                advance()
            };
            *timing = sample;
            result
        } else {
            player.advance_host_frame_with_retries(budget as usize)
        };
        let completed = match step {
            Ok(completed) => completed,
            Err(error) => return Err(format!("Script: {error:#}\n{}", runtime_diagnostic(id, player, true))),
        };
        if completed || player.quit_requested() {
            sessions.frame_retries.remove(&id);
        } else {
            let retries = sessions.frame_retries.entry(id).or_default();
            if retries.stalled(player.host_pending_ordinary_execution(), player.host_frame_retry_delay_ms() == 0) {
                sessions.error = CString::new(runtime_diagnostic(id, player, true).replace('\0', " "))
                    .unwrap_or_default();
                return Ok(3);
            }
        }
        player.limit_host_diagnostics(10_000, 1_000);
        let result = if player.quit_requested() {
            2
        } else if !completed {
            0
        } else if player.has_unsubmitted_movie_frame().map_err(|cause| cause.to_string())? {
            FRAME_MOVIE
        } else if player.fast_forward_preview_skipped()
            || sessions.published_frames.get(&id).is_some_and(|frame| frame.matches_player(player)) {
            FRAME_UNCHANGED
        } else {
            FRAME_CHANGED
        };
        if result == FRAME_UNCHANGED {
            mailbox.discard_older_presentation();
            mailbox.resolve_inputs_without_present("unchanged");
        } else if result == 2 {
            mailbox.resolve_inputs_without_present("quit");
        }
        #[cfg(feature = "diagnostics")]
        if completed {
            if let (Some(output), Some(trace)) = (story_row, sessions.story_traces.get_mut(&id)) {
                *output = trace.observe(player.host_story_trace()).map_or(std::ptr::null(), CStr::as_ptr);
            }
        }
        Ok(result)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_size(id: u64, axis: u32) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        if axis > 1 { return Err("Android size axis exceeds one".into()); }
        Ok(player.logical_size()[axis as usize] as i32)
    })
}

/// Touch platforms consume game cursor moves as a virtual pointer. The
/// logical input state was already updated by the common input device.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_take_pointer(id: u64, output: *mut i32) -> i32 {
    call(-1, |sessions| {
        if output.is_null() { return Err("Android pointer output is null".into()); }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(point) = player.take_host_pointer_request() else { return Ok(0); };
        unsafe { std::ptr::copy_nonoverlapping(point.as_ptr(), output, 2); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_take_clipboard(id: u64) -> *const c_char {
    call(std::ptr::null(), |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(text) = player.take_host_clipboard_request() else { return Ok(std::ptr::null()); };
        sessions.clipboard = CString::new(text).map_err(|_| "Clipboard contains a zero byte")?;
        Ok(sessions.clipboard.as_ptr())
    })
}

/// 0=no new request, 1=hidden, 2=visible, -1=session failure.
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_take_cursor_visibility(id: u64) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        Ok(match player.take_host_cursor_visibility_request() {
            None => 0, Some(false) => 1, Some(true) => 2,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_cursor_image(id: u64, output: *mut *const u8, length: *mut usize) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Cursor image output is null".into()); }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(image) = player.take_host_cursor_image() else { return Ok(0); };
        let bytes = &mut sessions.window_ui;
        bytes.clear();
        if let Some(image) = image {
            for value in [image.width, image.height, image.hotspot[0], image.hotspot[1]] {
                bytes.extend_from_slice(&u32::from(value).to_le_bytes());
            }
            bytes.extend_from_slice(&image.rgba);
        } else { bytes.extend_from_slice(&0u32.to_le_bytes()); }
        unsafe { *output = bytes.as_ptr(); *length = bytes.len(); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_text_entry(id: u64, output: *mut *const u8, length: *mut usize) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Text-entry output is null".into()); }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(request) = player.take_host_text_entry() else { return Ok(0); };
        if !(1..=1023).contains(&request.limit) { return Err("Invalid text-entry maximum".into()); }
        let bytes = &mut sessions.window_ui;
        bytes.clear();
        append_message_bytes(bytes, &request.id.to_le_bytes())?;
        append_message_bytes(bytes, &(request.limit as u32).to_le_bytes())?;
        append_message_bytes(bytes, &u32::from(request.allow_cancel).to_le_bytes())?;
        for value in [request.title, request.initial] {
            append_message_bytes(bytes, &(value.len() as u32).to_le_bytes())?;
            append_message_bytes(bytes, value.as_bytes())?;
        }
        unsafe { *output = bytes.as_ptr(); *length = bytes.len(); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_text_entry_result(id: u64, request: u64, accepted: i32,
    text: *const u8, length: usize) -> i32 {
    call(-1, |sessions| {
        if !(0..=1).contains(&accepted) || length > 4096 || (length != 0 && text.is_null()) {
            return Err("Invalid text-entry result".into());
        }
        let bytes = if length == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(text, length) } };
        let value = (accepted != 0)
            .then(|| std::str::from_utf8(bytes).map(|text| text.replace('\0', "")))
            .transpose().map_err(|_| "Text-entry result is not UTF-8")?;
        // A result can arrive after the FES task that opened the keyboard has closed.
        sessions.players.get_mut(&id).ok_or("Android session is absent")?
            .complete_host_text_entry(request, value);
        Ok(0)
    })
}

/// Shared General policy: bit0 inhibits screen power-off, bit1 enables camouflage.
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_general_window_policy(id: u64) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        Ok(player.host_general_window_policy() as i32)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_general_window_caption(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("General caption output is null".into()); }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        sessions.window_ui = player.host_general_camouflage_title()
            .map_err(|error| format!("General camouflage title: {error:#}"))?.into_bytes();
        unsafe { *output = sessions.window_ui.as_ptr(); *length = sessions.window_ui.len(); }
        Ok(1)
    })
}

/// Original window commands have priority. Image UI uses the same poll and
/// payload slots only when the ordinary window queue has no command.
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_take_window_request(id: u64) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        Ok(match player.take_host_window_request() {
            None => {
                let Some(request) = player.take_host_image_import_request() else { return Ok(0); };
                let kind = match &request {
                    HostImageImportRequest::Select { .. } => 8,
                    HostImageImportRequest::ConfirmOverwrite { .. } => 9,
                };
                sessions.image_import_ui.insert(id, request);
                kind
            }
            Some(cs2_player_core::HostWindowRequest::ToggleFullscreen) => 1,
            Some(cs2_player_core::HostWindowRequest::Minimize) => 2,
            Some(cs2_player_core::HostWindowRequest::Settings) => 3,
            Some(cs2_player_core::HostWindowRequest::Menu) => 4,
            Some(cs2_player_core::HostWindowRequest::MenuConfirmation) => 5,
            Some(cs2_player_core::HostWindowRequest::SystemVolume) => 6,
            Some(cs2_player_core::HostWindowRequest::MenuInfo) => 7,
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_request_fullscreen(id: u64, fullscreen: i32) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        player.request_host_fullscreen(fullscreen != 0)
            .map_err(|error| format!("Fullscreen request: {error:#}"))?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_window_mode(id: u64, windowed: i32) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let mode = match windowed {
            -1 => None, 0 | 1 => Some(windowed as u32),
            _ => return Err("Android window result must be -1, zero or one".into()),
        };
        player.complete_host_window_request(mode).map_err(|error| format!("Window request: {error:#}"))?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_window_ui(
    id: u64, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Window UI output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        if let Some(request) = sessions.image_import_ui.remove(&id) {
            let bytes = &mut sessions.window_ui;
            bytes.clear();
            match request {
                HostImageImportRequest::Select { id, .. } => {
                    append_message_bytes(bytes, &8u32.to_le_bytes())?;
                    append_message_bytes(bytes, &id.to_le_bytes())?;
                }
                HostImageImportRequest::ConfirmOverwrite { id, destination } => {
                    let name = destination.file_name().and_then(|part| part.to_str())
                        .ok_or("Image import has no display name")?;
                    append_message_bytes(bytes, &9u32.to_le_bytes())?;
                    append_message_bytes(bytes, &id.to_le_bytes())?;
                    append_message_bytes(bytes, &(name.len() as u32).to_le_bytes())?;
                    append_message_bytes(bytes, name.as_bytes())?;
                }
            }
        } else {
            sessions.window_ui = player.host_window_ui_payload().map_err(|error| format!("Window UI: {error:#}"))?;
        }
        unsafe { *output = sessions.window_ui.as_ptr(); *length = sessions.window_ui.len(); }
        Ok(1)
    })
}

/// The Java owner keeps the read-only descriptor alive for this call. Only
/// the duplicate is retained across JNI and handed to the image copy worker.
#[cfg(unix)]
fn duplicate_image_file(fd: i32) -> Result<std::fs::File, String> {
    use std::os::fd::BorrowedFd;
    if fd < 0 { return Err("Invalid image descriptor".into()); }
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    borrowed.try_clone_to_owned().map(std::fs::File::from).map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn duplicate_image_file(_: i32) -> Result<std::fs::File, String> {
    Err("Document descriptors require a Unix host".into())
}

/// # Safety
/// For a selection, `name` spans `length` readable UTF-8 bytes and `fd`
/// remains a valid read-only document descriptor until return.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_image_import_result(
    id: u64, request: u64, action: i32, fd: i32, name: *const u8, length: usize,
) -> i32 {
    call(-1, |sessions| {
        let Some(player) = sessions.players.get_mut(&id) else { return Ok(0); };
        let accepted = match action {
            0 => player.complete_host_image_import_selection(request, Ok(None)),
            1 => {
                let display = if !name.is_null() && (1..=1024).contains(&length) {
                    std::str::from_utf8(unsafe { std::slice::from_raw_parts(name, length) }).ok()
                } else { None };
                match display.ok_or_else(|| "Invalid image display name".to_owned())
                    .and_then(|name| duplicate_image_file(fd).map(|file| (name.to_owned(), file)))
                {
                    Ok((name, file)) => player.complete_host_image_import_document(request, name, file),
                    Err(error) => player.complete_host_image_import_selection(request, Err(error)),
                }
            }
            2 => player.complete_host_image_import_selection(request, Err("Document selection or open failed".into())),
            3 | 4 => player.complete_host_image_import_overwrite(request, Ok(action == 4)),
            5 => player.complete_host_image_import_overwrite(request, Err("Overwrite confirmation failed".into())),
            _ => return Err("Invalid image import action".into()),
        };
        Ok(i32::from(accepted))
    })
}

/// 1=close settings, 2=menu installed, 3=menu command, 4=confirmation, 5=OS volume receipt.
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_window_ui_action(
    id: u64, request: u64, action: u32, a: u32, _b: u32, _c: u32,
) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let result = match action {
            1 => player.close_host_effect_settings(request),
            2 => player.complete_host_game_menu(request),
            3 => player.host_game_menu_command(request, a),
            4 => {
                if a > 1 { return Err("Menu confirmation must be Boolean".into()); }
                player.complete_host_menu_confirmation(request, a != 0)
            }
            5 => {
                if a > 1 { return Err("System-volume result must be Boolean".into()); }
                player.complete_host_system_volume(request, if a != 0 { Ok(()) }
                    else { Err("Android Settings.ACTION_SOUND_SETTINGS was rejected by the actual host".into()) })
            }
            6 => player.complete_host_fes_menu_info(request),
            _ => return Err("Invalid window UI action".into()),
        };
        result.map_err(|error| format!("Window UI result: {error:#}"))?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_settings_font_preview(
    id: u64, request: u64, face: u32, bold: u32, output: *mut *const u8, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Font preview output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get(&id).ok_or("Android session is absent")?;
        sessions.window_ui = player.host_settings_font_preview(request, face, bold)
            .map_err(|error| format!("Font preview: {error:#}"))?;
        unsafe { *output = sessions.window_ui.as_ptr(); *length = sessions.window_ui.len(); }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_settings_apply(
    id: u64, request: u64, bytes: *const u8, length: usize,
) -> i32 {
    call(-1, |sessions| {
        if bytes.is_null() || length > 16 * 1024 { return Err("Invalid settings Apply record".into()); }
        let bytes = unsafe { std::slice::from_raw_parts(bytes, length) };
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        player.apply_host_settings_payload(request, bytes).map_err(|error| format!("Settings Apply: {error:#}"))?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_take_clipboard_wide(
    id: u64, output: *mut *const u16, length: *mut usize,
) -> i32 {
    call(-1, |sessions| {
        if output.is_null() || length.is_null() { return Err("Clipboard output is null".into()); }
        unsafe { *output = std::ptr::null(); *length = 0; }
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let Some(units) = player.take_host_clipboard_units() else { return Ok(0); };
        sessions.clipboard_units = units;
        unsafe { *output = sessions.clipboard_units.as_ptr(); *length = sessions.clipboard_units.len(); }
        Ok(1)
    })
}

fn apply_input(player: &mut HeadlessPlayer, kind: u32, a: i32, b: i32) -> Result<(), String> {
    let event = match kind {
        0 => InputEvent::MouseMove { x: a, y: b },
        1 | 2 => {
            let key = InputKey::MouseButton(u8::try_from(a).map_err(|_| "Invalid pointer button")?);
            if kind == 1 { InputEvent::KeyDown(key) } else { InputEvent::KeyUp(key) }
        }
        3 | 4 => {
            player.apply_host_text_key(a as u32, kind == 3)
                .map_err(|error| format!("Text key: {error:#}"))?;
            return Ok(());
        }
        6 => InputEvent::KeyDown(InputKey::MouseWheel(a)),
        7 => InputEvent::QuitRequested,
        9 | 10 => {
            player.apply_host_text_input(if kind == 9 {
                MessageTextInputEvent::ImeEnabled(a != 0)
            } else { MessageTextInputEvent::Cancel })
                .map_err(|error| format!("IME mode: {error:#}"))?;
            return Ok(());
        }
        11 => {
            player.apply_host_text_input(MessageTextInputEvent::Focus(a != 0))
                .map_err(|error| format!("Window focus: {error:#}"))?;
            return Ok(());
        }
        _ => return Err("Unknown Android input kind".into()),
    };
    player.apply_host_input(event).map_err(|error| format!("Input: {error:#}"))
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_input(id: u64, kind: u32, a: i32, b: i32) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        if kind == 5 {
            if a == 0 {
                let mailbox = sessions.mailboxes.get(&id).ok_or("Android session mailbox is absent")?;
                mailbox.discard_older_presentation();
                let inputs = mailbox.with(|state| {
                    state.pending.clear();
                    state.consumed.clear();
                    std::mem::take(&mut state.photon_pending)
                })?;
                report_unresolved_inputs(id, inputs, "pause");
            } else {
                player.restore_resource_cache_budgets();
            }
            let pending = player.begin_host_paused(a == 0).map_err(|error| format!("Pause host: {error:#}"))?;
            player.apply_host_text_input(MessageTextInputEvent::Focus(a != 0))
                .map_err(|error| format!("Input focus: {error:#}"))?;
            return Ok(i32::from(pending));
        }
        if kind == 8 {
            return player.begin_audio_suspended(a != 0).map(i32::from)
                .map_err(|error| format!("Audio focus: {error:#}"));
        }
        // A lifecycle acknowledgement must be polled even with no surface
        // or frame scheduled, including while the Activity is in background.
        if kind == 12 {
            return player.poll_host_movie_lifecycle().map(i32::from)
                .map_err(|error| format!("Movie lifecycle: {error:#}"));
        }
        apply_input(player, kind, a, b)?;
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_text(
    id: u64, kind: u32, bytes: *const u8, length: usize, start: i32, end: i32,
) -> i32 {
    call(-1, |sessions| {
        if bytes.is_null() || length > 1024 * 1024 { return Err("Android text is absent or exceeds 1 MiB".into()); }
        let text = std::str::from_utf8(unsafe { std::slice::from_raw_parts(bytes, length) })
            .map_err(|_| "Android text is not UTF-8")?.to_owned();
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let event = match kind {
            0 => MessageTextInputEvent::Commit(text),
            1 => MessageTextInputEvent::Preedit {
                text, selection: if start < 0 || end < 0 { None } else { Some([start as u32, end as u32]) },
            },
            2 => MessageTextInputEvent::HardwareText(text),
            _ => return Err("Unknown Android text kind".into()),
        };
        player.apply_host_text_input(event).map_err(|error| format!("Text input: {error:#}"))?;
        Ok(0)
    })
}

/// Caller owns a locked RGBA_8888 ANativeWindow buffer. The stride is in
/// pixels, as specified by ANativeWindow_Buffer, and may exceed the width.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_copy_frame(
    buffer: *mut u8, width: i32, height: i32, stride: i32,
) -> i32 {
    with_presentation(-1, |frame, _| {
        let [logical_width, logical_height] = frame.frame.size();
        if buffer.is_null() || width != logical_width as i32 || height != logical_height as i32 || stride < width {
            return Err("Android surface buffer does not match the logical frame".into());
        }
        let stride_bytes = (stride as usize).checked_mul(4).ok_or("Android surface stride overflows")?;
        let length = stride_bytes.checked_mul(height as usize).filter(|&n| n <= 512 * 1024 * 1024)
            .ok_or("Android surface exceeds its size limit")?;
        let destination = unsafe { std::slice::from_raw_parts_mut(buffer, length) };
        let Ok(pixels) = frame.frame.try_rgba() else { return Ok(-2); };
        let row_bytes = logical_width as usize * 4;
        for row in 0..logical_height as usize {
            destination[row * stride_bytes..row * stride_bytes + row_bytes]
                .copy_from_slice(&pixels[row * row_bytes..(row + 1) * row_bytes]);
        }
        Ok(0)
    })
}

/// Borrows the frame owned by this thread's current presentation. The pointer
/// is valid only until the caller ends that presentation on the same thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_borrow_frame_rgba(pixels: *mut *const u8) -> i32 {
    with_presentation(-1, |frame, _| {
        if pixels.is_null() {
            return Err("Android frame pointer output is absent".into());
        }
        let Ok(rgba) = frame.frame.try_rgba() else { return Ok(-2); };
        unsafe { pixels.write(rgba.as_ptr()); }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_publish_frame(id: u64, revision: u64) -> i32 {
    call(-1, |sessions| {
        let player = sessions.players.get_mut(&id).ok_or("Android session is absent")?;
        let frame = player.host_presentation_frame();
        let device_revision = player.host_device_frame_revision();
        let policy = requested_presentation_policy(player.host_fast_forward_active());
        let [width, height] = frame.size();
        if u64::from(width) * u64::from(height) * 4 > 512 * 1024 * 1024 {
            return Err("Android frame exceeds its size limit".into());
        }
        let published = Arc::new(PresentationFrame {
            id, revision, device_revision, frame,
        });
        let mailbox = sessions.mailboxes.get(&id).ok_or("Android session mailbox is absent")?;
        let (old, overflow) = mailbox.with(|state| {
            let inputs = std::mem::take(&mut state.photon_pending);
            let overflow = append_presentation_inputs(&mut state.output.inputs, inputs);
            let old = state.output.publish(Arc::clone(&published), policy);
            (old, overflow)
        })?;
        sessions.published_frames.insert(id, published);
        drop(old);
        report_unresolved_inputs(id, overflow, "queue_overflow");
        Ok(0)
    })
}

fn report_unresolved_inputs(id: u64, inputs: impl IntoIterator<Item = (u64, u64)>, reason: &str) {
    for (input_id, input) in inputs {
        input_report(&format!("input_photon_unresolved session={id} input_id={input_id} input_mono_us={input} reason={reason}"));
    }
}

fn append_presentation_inputs(
    queue: &mut VecDeque<(u64, u64)>, inputs: VecDeque<(u64, u64)>,
) -> Vec<(u64, u64)> {
    queue.extend(inputs);
    let discarded = queue.len().saturating_sub(64);
    queue.drain(..discarded).collect()
}

fn with_presentation<T: Copy>(
    failure: T,
    operation: impl FnOnce(&PresentationFrame, &mut VecDeque<(u64, u64)>) -> Result<T, String>,
) -> T {
    call(failure, |_| PRESENTATION_FRAME.with_borrow_mut(|slot| {
        let (frame, inputs) = slot.as_mut().ok_or("Android presentation has no frame")?;
        operation(frame, inputs)
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_begin_presentation(
    id: u64, revision: *mut u64, width: *mut i32, height: *mut i32,
) -> i32 {
    call(-1, |_| {
        if revision.is_null() || width.is_null() || height.is_null() {
            return Err("Android presentation output pointer is absent".into());
        }
        let Some(shared) = lookup_mailbox(id) else { return Ok(-2); };
        let next = {
            let mut state = shared.lock().map_err(|_| "Android session mailbox is poisoned")?;
            state.as_mut().and_then(|state| {
                Some((state.output.acquire()?, std::mem::take(&mut state.output.inputs)))
            })
        };
        let Some((frame, inputs)) = next else { return Ok(-2); };
        let [w, h] = frame.frame.size();
        unsafe {
            revision.write(frame.revision);
            width.write(w as i32);
            height.write(h as i32);
        }
        PRESENTATION_FRAME.with_borrow_mut(|slot| *slot = Some((frame, inputs)));
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_end_presentation(result: i32) -> i32 {
    call(-1, |_| {
        let (frame, mut inputs) = PRESENTATION_FRAME.with_borrow_mut(Option::take)
            .ok_or("Android presentation has no frame")?;
        if result == -2 {
            let discarded = lookup_mailbox(frame.id).and_then(|shared| {
                let mut state = shared.lock().ok()?;
                let output = &mut state.as_mut()?.output;
                let older = output.older.take();
                let discarded = append_presentation_inputs(&mut inputs, std::mem::take(&mut output.inputs));
                output.inputs = std::mem::take(&mut inputs);
                Some((older, discarded))
            });
            let (older, discarded) = discarded.unwrap_or_default();
            drop(older);
            report_unresolved_inputs(frame.id, discarded, "queue_overflow");
            report_unresolved_inputs(frame.id, inputs, "close");
        } else {
            report_unresolved_inputs(frame.id, inputs, "vulkan_unavailable");
        }
        if result == 0 {
            frame.frame.acknowledge_submission().map_err(|error| format!("{error:#}"))?;
        }
        Ok(result)
    })
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_vulkan_candidate(window: *mut std::ffi::c_void) -> i32 {
    with_presentation(0, |frame, _| {
        Ok(i32::from(std::ptr::NonNull::new(window).is_some_and(|window| {
            frame.frame.android_surface_candidate(window)
        })))
    })
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_present_vulkan(window: *mut std::ffi::c_void) -> i32 {
    with_presentation(-1, |frame, inputs| {
        let Some(window) = std::ptr::NonNull::new(window) else { return Ok(-2) };
        let result = unsafe {
            frame.frame.present_android_surface(window, frame.id, inputs.make_contiguous())
        };
        if result == 0 {
            inputs.clear();
        }
        Ok(result)
    })
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_detach_vulkan(id: u64) {
    if presentation_fifo_enabled() {
        let older = lookup_mailbox(id).and_then(|shared| shared.lock().ok()?.as_mut()?.output.older.take());
        drop(older);
    }
    HeadlessPlayer::detach_android_surface();
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_vulkan_display_stats_enable(enabled: i32) {
    HeadlessPlayer::set_android_vulkan_display_stats(enabled != 0);
}

/// The output must accommodate seven consecutive u64 values.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cs2_android_vulkan_display_stats(output: *mut u64) -> i32 {
    if output.is_null() { return 0; }
    let Some(stats) = HeadlessPlayer::android_vulkan_display_stats() else { return 0; };
    unsafe { std::ptr::copy_nonoverlapping(stats.as_ptr(), output, stats.len()) };
    1
}

/// Valid until the next failing operation on this same worker thread.
#[unsafe(no_mangle)]
pub extern "C" fn cs2_android_last_error() -> *const c_char {
    SESSIONS.with(|sessions| sessions.borrow().error.as_ptr())
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    fn player(name: &str) -> Result<HeadlessPlayer, Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("cs2-presentation-{name}-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let player = HeadlessPlayer::open_with_save_root(&root, root.join("profile"));
        std::fs::remove_dir(&root)?;
        Ok(player?)
    }

    fn publish(
        player: &mut HeadlessPlayer, output: &mut FrameOutput, revision: u64,
        device_revision: Option<u64>, policy: PresentationPolicy,
    ) -> [Option<Arc<PresentationFrame>>; 2] {
        output.publish(Arc::new(PresentationFrame {
            id: 1, revision, device_revision, frame: player.host_presentation_frame(),
        }), policy)
    }

    fn revisions(frames: [Option<Arc<PresentationFrame>>; 2]) -> [Option<u64>; 2] {
        frames.map(|frame| frame.map(|frame| frame.revision))
    }

    #[test]
    fn egl_pixels_borrow_the_active_frame_until_presentation_ends() -> Result<(), Box<dyn std::error::Error>> {
        let mut player = player("egl-borrow")?;
        let frame = Arc::new(PresentationFrame {
            id: 1, revision: 1, device_revision: None, frame: player.host_presentation_frame(),
        });
        let expected = frame.frame.try_rgba()?.as_ptr();
        let mut borrowed = std::ptr::null();
        assert_eq!(unsafe { cs2_android_borrow_frame_rgba(&mut borrowed) }, -1);
        PRESENTATION_FRAME.with_borrow_mut(|slot| *slot = Some((frame, VecDeque::new())));
        assert_eq!(unsafe { cs2_android_borrow_frame_rgba(&mut borrowed) }, 0);
        assert_eq!(borrowed, expected);
        assert_eq!(cs2_android_end_presentation(-1), -1);
        assert_eq!(unsafe { cs2_android_borrow_frame_rgba(&mut borrowed) }, -1);
        Ok(())
    }

    #[test]
    fn presentation_fifo_keeps_one_unacquired_frame_and_latest_replay() -> Result<(), Box<dyn std::error::Error>> {
        let mut player = player("fifo")?;
        let mut output = FrameOutput::default();
        assert_eq!(revisions(publish(&mut player, &mut output, 1, Some(1), PresentationPolicy::Latest)), [None, None]);
        assert_eq!(revisions(publish(&mut player, &mut output, 2, Some(2), PresentationPolicy::BoundedFifo1)), [None, None]);
        assert_eq!(revisions(publish(&mut player, &mut output, 3, Some(3), PresentationPolicy::BoundedFifo1)), [None, Some(2)]);
        assert_eq!(output.older.as_ref().map(|frame| frame.revision), Some(1));
        assert_eq!(output.latest.as_ref().map(|frame| frame.revision), Some(3));
        assert_eq!(output.acquire().unwrap().revision, 1);
        assert_eq!(output.acquire().unwrap().revision, 3);
        assert_eq!(output.acquire().unwrap().revision, 3);
        assert_eq!(revisions(publish(&mut player, &mut output, 4, Some(4), PresentationPolicy::BoundedFifo1)), [None, Some(3)]);
        assert!(output.older.is_none());
        assert_eq!(revisions(publish(&mut player, &mut output, 5, Some(5), PresentationPolicy::BoundedFifo1)), [None, None]);
        assert_eq!(revisions(publish(&mut player, &mut output, 6, Some(6), PresentationPolicy::Latest)), [Some(4), Some(5)]);
        assert_eq!(output.acquire().unwrap().revision, 6);
        Ok(())
    }

    #[test]
    fn presentation_revision_and_input_barriers_force_latest() -> Result<(), Box<dyn std::error::Error>> {
        let mut player = player("barriers")?;
        let mut output = FrameOutput::default();
        assert_eq!(revisions(publish(&mut player, &mut output, 1, Some(10), PresentationPolicy::BoundedFifo1)), [None, None]);
        assert_eq!(revisions(publish(&mut player, &mut output, 2, Some(10), PresentationPolicy::BoundedFifo1)), [None, Some(1)]);
        assert!(output.older.is_none());
        assert_eq!(output.acquire().unwrap().revision, 2);

        assert_eq!(revisions(publish(&mut player, &mut output, 3, Some(11), PresentationPolicy::BoundedFifo1)), [None, Some(2)]);
        output.inputs.push_back((9, 90));
        assert_eq!(revisions(publish(&mut player, &mut output, 4, Some(12), PresentationPolicy::BoundedFifo1)), [None, Some(3)]);
        assert!(output.older.is_none());
        assert_eq!(output.acquire().unwrap().revision, 4);
        assert_eq!(std::mem::take(&mut output.inputs), VecDeque::from([(9, 90)]));

        assert_eq!(revisions(publish(&mut player, &mut output, 5, None, PresentationPolicy::BoundedFifo1)), [None, Some(4)]);
        assert_eq!(revisions(publish(&mut player, &mut output, 6, Some(6), PresentationPolicy::BoundedFifo1)), [None, Some(5)]);
        assert!(output.older.is_none());
        assert_eq!(output.acquire().unwrap().revision, 6);
        Ok(())
    }

    #[test]
    fn presentation_retries_keep_input_order_within_the_queue_limit() {
        let mut retry = (0..40).map(|id| (id, id + 1)).collect();
        let pending = (40..80).map(|id| (id, id + 1)).collect();
        let discarded = append_presentation_inputs(&mut retry, pending);
        assert_eq!(discarded, (0..16).map(|id| (id, id + 1)).collect::<Vec<_>>());
        assert_eq!(retry, (16..80).map(|id| (id, id + 1)).collect::<VecDeque<_>>());
    }

    #[test]
    fn mailbox_isolates_sessions_and_rejects_producers_after_close() -> Result<(), String> {
        let first = SessionMailbox::register(u64::MAX - 1)?;
        let second = SessionMailbox::register(u64::MAX)?;
        assert_eq!(cs2_android_enqueue_input(first.id, 0, 10, 20, 0, 0, 0), 0);
        assert_eq!(cs2_android_enqueue_input(first.id, 0, 30, 40, 0, 0, 0), 0);
        assert_eq!(cs2_android_enqueue_input(first.id, 1, 0, 0, 0, 0, 0), 0);
        let pending = first.with(|state| {
            state.pending.iter().map(|event| (event.kind, event.a, event.b)).collect::<Vec<_>>()
        })?;
        assert_eq!(pending, [(0, 30, 40), (1, 0, 0)]);
        assert!(second.with(|state| state.pending.is_empty())?);

        let id = first.id;
        let producer = lookup_mailbox(id).ok_or("test mailbox disappeared")?;
        drop(first);
        assert!(producer.lock().map_err(|_| "test mailbox is poisoned")?.is_none());
        assert_eq!(cs2_android_enqueue_input(id, 1, 0, 0, 0, 0, 0), -1);
        assert_eq!(cs2_android_enqueue_input(second.id, 1, 0, 0, 0, 0, 0), 0);
        Ok(())
    }
}

#[cfg(test)]
mod story_trace_tests {
    use super::*;

    #[test]
    fn sequences_transitions_and_repeats_only_on_heartbeat() {
        let mut trace = StoryTrace::new(1);
        let session = trace.session;
        let expected = format!("v1 session={session} seq=1 frame=5 state=page scene=Scene_1.cst-2 group=-1 record=9");
        assert_eq!(trace.observe((5, "page", "Scene_1.cst-2", -1, 9)).unwrap().to_str().unwrap(), expected);
        assert!(trace.observe((5, "page", "Scene_1.cst-2", -1, 9)).is_none());
        assert!(trace.observe((34, "page", "Scene_1.cst-2", -1, 9)).is_none());
        assert_eq!(trace.observe((35, "page", "Scene_1.cst-2", -1, 9)).unwrap().to_str().unwrap(),
            expected.replace("frame=5", "frame=35"));
        for (index, snapshot) in [
            (36, "choice", "Scene_1.cst-2", -1, 9),
            (37, "choice", "next", -1, 9),
            (38, "choice", "next", 2, 9),
            (39, "choice", "next", 2, 10),
            (40, "ended", "next", 2, 10),
        ].into_iter().enumerate() {
            let (frame, state, scene, group, record) = snapshot;
            let seq = index + 2;
            assert_eq!(trace.observe(snapshot).unwrap().to_str().unwrap(),
                format!("v1 session={session} seq={seq} frame={frame} state={state} scene={scene} group={group} record={record}"));
        }
        assert!(trace.observe((0, "ended", "next", 2, 10)).is_none());
        assert!(trace.observe((29, "ended", "next", 2, 10)).is_none());
        assert!(trace.observe((30, "ended", "next", 2, 10)).unwrap().to_str().unwrap().contains(" seq=6 "));
    }

    #[test]
    fn resets_sequence_per_session_and_redacts_invalid_fields() {
        let mut first = StoryTrace::new(1);
        let mut second = StoryTrace::new(2);
        assert!(first.session > 0 && second.session > first.session);
        let too_long = "a".repeat(STORY_SCENE_LIMIT + 1);
        for (index, scene) in ["", "line of dialogue", "dir/scene", "dir\\scene", "a\nforged", "\0", "\u{00e9}", &too_long].into_iter().enumerate() {
            let frame = index as u64;
            let session = first.session;
            let record = index as i32;
            let seq = index + 1;
            assert_eq!(first.observe((frame, "bad state", scene, i32::MIN, record)).unwrap().to_str().unwrap(),
                format!("v1 session={session} seq={seq} frame={frame} state=unknown scene=- group=-2147483648 record={record}"));
        }
        let session = second.session;
        let frame = u64::MAX;
        let scene = "Z".repeat(STORY_SCENE_LIMIT);
        assert_eq!(second.observe((frame, "active", &scene, i32::MAX, i32::MIN)).unwrap().to_str().unwrap(),
            format!("v1 session={session} seq=1 frame={frame} state=active scene={scene} group=2147483647 record=-2147483648"));
    }
}
