//! FFmpeg decoding and a portable PTS scheduler; no guest EXE/DLL is loaded.
use crate::media_input::MediaInput;
use crate::media_process::{Cancellation, DecoderDeadline, DecoderProcess, error, send_bounded};
pub use crate::movie_audio::{MovieAudioFactory, MovieAudioOutput};
use cs2_formats::{MovieMetadata, MovieTimeBase};
use cs2_runtime::resource_router::ResourceMode;
use cs2_runtime::{
    MovieHost, MovieLoadResult, MovieRequest, PlaybackState, ResourceIndex, RuntimeError,
    RuntimeResult,
};
use std::collections::{HashMap, VecDeque};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const MOVIE_PCM_FRAMES: usize = 480;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovieFormat {
    MpegProgramStream,
    Webm,
    Avi,
    Mp4,
    WindowsMedia,
    MpegVideo,
}

impl MovieFormat {
    #[cfg(target_os = "android")]
    pub(super) fn demuxer_name(self) -> &'static str {
        self.demuxer()
    }

    fn demuxer(self) -> &'static str {
        match self {
            Self::MpegProgramStream => "mpeg",
            Self::Webm => "webm",
            Self::Avi => "avi",
            Self::Mp4 => "mov",
            Self::WindowsMedia => "asf",
            Self::MpegVideo => "mpegvideo",
        }
    }

    fn detect(prefix: &[u8]) -> RuntimeResult<Self> {
        if prefix.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            return Ok(Self::Webm);
        }
        if prefix.starts_with(&[0, 0, 1, 0xba]) {
            return Ok(Self::MpegProgramStream);
        }
        if prefix.starts_with(&[0, 0, 1, 0xb3]) {
            return Ok(Self::MpegVideo);
        }
        if prefix.starts_with(b"RIFF") && prefix.get(8..12) == Some(b"AVI ") {
            return Ok(Self::Avi);
        }
        if prefix.get(4..8).is_some_and(|tag| {
            matches!(
                tag,
                b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip"
            )
        }) {
            return Ok(Self::Mp4);
        }
        if prefix.starts_with(&[
            0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0, 0xaa, 0, 0x62, 0xce,
            0x6c,
        ]) {
            return Ok(Self::WindowsMedia);
        }
        Err(error(
            "movie signature is not MPEG, WebM, AVI, MP4 or ASF/WMV",
        ))
    }
}

#[derive(Debug, Clone)]
pub struct MovieFrame {
    pub width: u32,
    pub height: u32,
    pub presentation_time: f64,
    pub rgba: Arc<[u8]>,
}

pub trait MovieFramePresenter: Send + Sync {
    fn present(&self, handle: u64, frame: Arc<MovieFrame>) -> RuntimeResult<()>;
}

struct PublishedMovieFrame {
    handle: u64,
    first_sequence: u64,
    sequence: u64,
    frame: Arc<MovieFrame>,
    composition: Option<cs2_renderer::RgbaFrame>,
}

pub struct MovieFrameSurface {
    latest: Mutex<Option<PublishedMovieFrame>>,
    upload_slot: Arc<()>,
    sequence: AtomicU64,
    presented: Mutex<HashMap<u64, (u64, f64)>>,
    #[cfg(target_os = "android")]
    trace: Mutex<Option<Arc<crate::movie_android::MovieTrace>>>,
    visible: AtomicBool,
    game_drawing: AtomicBool,
    rectangle: Mutex<Option<[i32; 4]>>,
}

impl Default for MovieFrameSurface {
    fn default() -> Self {
        Self {
            latest: Mutex::new(None),
            upload_slot: Arc::new(()),
            sequence: AtomicU64::new(0),
            presented: Mutex::new(HashMap::new()),
            #[cfg(target_os = "android")]
            trace: Mutex::new(None),
            visible: AtomicBool::new(false),
            game_drawing: AtomicBool::new(false),
            rectangle: Mutex::new(None),
        }
    }
}

impl MovieFrameSurface {
    pub fn display_rectangle(&self) -> RuntimeResult<Option<[i32; 4]>> {
        self.rectangle
            .lock()
            .map(|rectangle| *rectangle)
            .map_err(|_| error("movie display rectangle was poisoned"))
    }

    pub fn displaying_movie(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    pub fn latest(&self) -> RuntimeResult<Option<(u64, Arc<MovieFrame>)>> {
        if !self.visible.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.retained_frame()
    }

    fn retained_frame(&self) -> RuntimeResult<Option<(u64, Arc<MovieFrame>)>> {
        self.latest
            .lock()
            .map(|frame| frame.as_ref().map(|p| (p.handle, p.frame.clone())))
            .map_err(|_| error("movie frame surface was poisoned"))
    }

    pub fn take_latest(&self) -> RuntimeResult<Option<(u64, Arc<MovieFrame>)>> {
        self.latest
            .lock()
            .map(|mut frame| frame.take().map(|p| (p.handle, p.frame)))
            .map_err(|_| error("movie frame surface was poisoned"))
    }

    /// Call only after the window/backend has successfully presented this frame.
    pub fn mark_presented(&self, handle: u64, time: f64) -> RuntimeResult<()> {
        if !time.is_finite() || time < 0.0 {
            return Err(error("invalid presented movie timestamp"));
        }
        let latest = self
            .latest
            .lock()
            .map_err(|_| error("movie frame surface was poisoned"))?;
        if latest.as_ref().is_none_or(|frame| frame.handle != handle) {
            // A queued UI frame may finish after synchronous source release.
            // Its receipt must not resurrect a released presentation clock.
            return Ok(());
        }
        self.presented
            .lock()
            .map_err(|_| error("movie presentation clock was poisoned"))?
            .entry(handle)
            .and_modify(|(_, last)| *last = (*last).max(time))
            .or_insert((0, time));
        Ok(())
    }

    pub(super) fn frame_for_composition(
        &self,
    ) -> RuntimeResult<Option<(u64, u64, Arc<MovieFrame>, cs2_renderer::RgbaFrame)>> {
        if !self.visible.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut latest = self.latest.lock().map_err(|_| error("movie frame surface was poisoned"))?;
        let Some(latest) = latest.as_mut() else { return Ok(None); };
        let composition = match &latest.composition {
            Some(frame) => frame.clone(),
            None => {
                let frame = cs2_renderer::RgbaFrame::from_shared_rgba8(
                    latest.frame.width, latest.frame.height, latest.frame.rgba.clone(),
                ).map_err(|failure| RuntimeError::Host(failure.to_string()))?
                    .with_upload_slot(self.upload_slot.clone());
                latest.composition = Some(frame.clone());
                frame
            }
        };
        Ok(Some((latest.handle, latest.sequence, latest.frame.clone(), composition)))
    }

    pub(super) fn needs_submission(&self, handle: u64, sequence: u64) -> RuntimeResult<bool> {
        let latest = self.latest.lock().map_err(|_| error("movie frame surface was poisoned"))?;
        if !Self::matches_receipt(&latest, handle, sequence) {
            return Ok(false);
        }
        let submitted = self.presented.lock().map_err(|_| error("movie presentation clock was poisoned"))?;
        Ok(submitted.get(&handle).is_none_or(|(previous, _)| *previous < sequence))
    }

    pub(super) fn mark_submitted(&self, handle: u64, sequence: u64, time: f64) -> RuntimeResult<()> {
        if !time.is_finite() || time < 0.0 {
            return Err(error("invalid submitted movie timestamp"));
        }
        let latest = self.latest.lock().map_err(|_| error("movie frame surface was poisoned"))?;
        if Self::matches_receipt(&latest, handle, sequence) {
            let mut submitted = self.presented.lock().map_err(|_| error("movie presentation clock was poisoned"))?;
            let previous = submitted.entry(handle).or_insert((0, time));
            if sequence > previous.0 {
                *previous = (sequence, time);
                #[cfg(target_os = "android")]
                self.trace_frame(handle, 4, "first_submitted", time);
            }
        }
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub(super) fn trace_frame(&self, handle: u64, bit: u8, stage: &str, time: f64) {
        if let Ok(trace) = self.trace.lock()
            && let Some(trace) = trace.as_ref().filter(|trace| trace.playback == handle)
        {
            trace.first(bit, stage, format_args!("pts={time:.6}"));
        }
    }

    fn matches_receipt(latest: &Option<PublishedMovieFrame>, handle: u64, sequence: u64) -> bool {
        latest.as_ref().is_some_and(|frame| {
            frame.handle == handle && (frame.first_sequence..=frame.sequence).contains(&sequence)
        })
    }

    fn presented_time(&self, handle: u64) -> RuntimeResult<Option<f64>> {
        Ok(self
            .presented
            .lock()
            .map_err(|_| error("movie presentation clock was poisoned"))?
            .get(&handle)
            .map(|(_, time)| *time))
    }

    fn clear(&self, handle: u64) -> RuntimeResult<()> {
        let mut latest = self
            .latest
            .lock()
            .map_err(|_| error("movie frame surface was poisoned"))?;
        if latest.as_ref().is_some_and(|frame| frame.handle == handle) {
            *latest = None;
        }
        self.presented
            .lock()
            .map_err(|_| error("movie presentation clock was poisoned"))?
            .remove(&handle);
        Ok(())
    }
}

impl MovieFramePresenter for MovieFrameSurface {
    fn present(&self, handle: u64, frame: Arc<MovieFrame>) -> RuntimeResult<()> {
        let mut latest = self.latest.lock().map_err(|_| error("movie frame surface was poisoned"))?;
        if latest.as_ref().is_some_and(|p| p.handle == handle && Arc::ptr_eq(&p.frame, &frame)) {
            return Ok(());
        }
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let first_sequence = latest.as_ref().filter(|previous| previous.handle == handle)
            .map_or(sequence, |previous| previous.first_sequence);
        *latest = Some(PublishedMovieFrame {
            handle, first_sequence, sequence, frame, composition: None,
        });
        Ok(())
    }
}

pub struct CallbackMoviePresenter<F>
where
    F: Fn(u64, Arc<MovieFrame>) -> RuntimeResult<()> + Send + Sync,
{
    callback: F,
}

impl<F> CallbackMoviePresenter<F>
where
    F: Fn(u64, Arc<MovieFrame>) -> RuntimeResult<()> + Send + Sync,
{
    pub fn new(callback: F) -> Self {
        Self { callback }
    }
}

impl<F> MovieFramePresenter for CallbackMoviePresenter<F>
where
    F: Fn(u64, Arc<MovieFrame>) -> RuntimeResult<()> + Send + Sync,
{
    fn present(&self, handle: u64, frame: Arc<MovieFrame>) -> RuntimeResult<()> {
        (self.callback)(handle, frame)
    }
}

#[derive(Clone)]
struct LoadedMovie {
    resource: String,
    rate_percent: Arc<AtomicU32>,
    #[cfg(not(target_os = "android"))]
    input: Arc<MediaInput>,
    #[cfg(target_os = "android")]
    source: crate::movie_android::MovieSource,
    #[cfg(target_os = "android")]
    trace: Arc<crate::movie_android::MovieTrace>,
    format: MovieFormat,
    metadata: MovieMetadata,
    width: u32,
    height: u32,
    has_audio: bool,
}

type MovieResolver = Arc<dyn Fn(&str) -> RuntimeResult<Box<dyn Read + Send>> + Send + Sync>;

enum PreparedMovie {
    Ready(LoadedMovie),
    Missing,
    Disabled,
}

struct MovieProbe {
    resolve: MovieResolver,
    enabled: bool,
    #[cfg(not(target_os = "android"))]
    ffmpeg: PathBuf,
    #[cfg(target_os = "android")]
    android_resources: Option<Arc<ResourceIndex>>,
}

struct MovieProbeWork {
    probe: MovieProbe,
    request: MovieRequest,
    sender: mpsc::SyncSender<RuntimeResult<PreparedMovie>>,
}

pub(super) struct MovieProbeTicket {
    work: Option<MovieProbeWork>,
    response: mpsc::Receiver<RuntimeResult<PreparedMovie>>,
}

pub(super) struct MovieStartTicket {
    state: Option<PlaybackState>,
    response: mpsc::Receiver<RuntimeResult<()>>,
    deadline: Instant,
    failure: Option<RuntimeError>,
    _owner: Arc<()>,
}

enum MovieCommand {
    Pause(bool, mpsc::SyncSender<RuntimeResult<()>>),
    HostPause(mpsc::SyncSender<RuntimeResult<()>>),
    Stop,
}

#[derive(Default)]
struct DecoderGroup {
    cancelled: AtomicBool,
    processes: Mutex<Vec<Cancellation>>,
}

impl DecoderGroup {
    fn register(&self, cancellation: Cancellation) -> RuntimeResult<()> {
        let mut processes = self
            .processes
            .lock()
            .map_err(|_| error("movie process list was poisoned"))?;
        processes.retain(|process| !process.cancelled());
        if self.cancelled.load(Ordering::Acquire) {
            cancellation.cancel();
            return Err(error("movie startup was cancelled"));
        }
        processes.push(cancellation);
        Ok(())
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(processes) = self.processes.lock() {
            for process in processes.iter() {
                process.cancel();
            }
        }
    }
}

struct ActiveMovie {
    commands: mpsc::Sender<MovieCommand>,
    decoders: Arc<DecoderGroup>,
    finished: mpsc::Receiver<RuntimeResult<()>>,
    last_time: Arc<AtomicU64>,
    looped: bool,
    thread: Option<JoinHandle<()>>,
    stop: Option<PendingMovieStop>,
}

struct PendingMovieStop {
    frame: Option<Arc<MovieFrame>>,
    time: Option<f64>,
    deadline: Instant,
    timed_out: bool,
}

impl ActiveMovie {
    fn send_command(&self, command: MovieCommand) -> RuntimeResult<()> {
        self.commands.send(command).map_err(|_| error("movie worker stopped before control delivery"))?;
        if let Some(worker) = &self.thread { worker.thread().unpark(); }
        Ok(())
    }
}

pub(super) struct MoviePauseTicket {
    response: mpsc::Receiver<RuntimeResult<()>>,
    deadline: Instant,
}

#[derive(Debug)]
pub(super) struct MovieHostPauseTicket {
    responses: Vec<mpsc::Receiver<RuntimeResult<()>>>,
    error: Option<RuntimeError>,
    deadline: Instant,
}

impl MovieHostPauseTicket {
    pub(super) fn poll(&mut self) -> RuntimeResult<bool> {
        let timed_out = Instant::now() >= self.deadline;
        let first_error = &mut self.error;
        self.responses.retain(|receiver| {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) if !timed_out => return true,
                Err(mpsc::TryRecvError::Empty) => Err(error("movie host pause acknowledgement timed out")),
                Err(mpsc::TryRecvError::Disconnected) => Err(error("movie worker stopped during host pause")),
            };
            if let Err(cause) = result {
                first_error.get_or_insert(cause);
            }
            false
        });
        if self.responses.is_empty() {
            return self.error.take().map_or(Ok(true), Err);
        }
        Ok(false)
    }

    fn wait(self) -> RuntimeResult<()> {
        let mut first = self.error;
        for receiver in self.responses {
            let result = receiver
                .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
                .map_err(|cause| error(format!("movie host pause acknowledgement: {cause}")))
                .and_then(|result| result);
            if let Err(cause) = result {
                first.get_or_insert(cause);
            }
        }
        first.map_or(Ok(()), Err)
    }
}

impl Drop for ActiveMovie {
    fn drop(&mut self) {
        if self.stop.is_none() && self.thread.as_ref().is_some_and(|worker| !worker.is_finished()) {
            let _ = self.send_command(MovieCommand::Stop);
        }
        self.decoders.cancel();
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

struct Completion {
    result: Result<(), String>,
    last_time: Option<f64>,
    natural: bool,
}

pub struct MpegMovieHost {
    resolve: MovieResolver,
    loaded: Option<LoadedMovie>,
    ffmpeg: PathBuf,
    next_handle: u64,
    active: HashMap<u64, ActiveMovie>,
    awaiting_first_frame: Option<(u64, Weak<()>)>,
    completed: HashMap<u64, Completion>,
    surface: Arc<MovieFrameSurface>,
    presenter: Option<Arc<dyn MovieFramePresenter>>,
    audio: Arc<dyn MovieAudioFactory>,
    enabled: bool,
    volume: Arc<AtomicU32>,
    host_paused: Arc<AtomicBool>,
    #[cfg(target_os = "android")]
    android_resources: Option<Arc<ResourceIndex>>,
    pub(super) planes: crate::movie_plane::MoviePlanes,
}

#[cfg(test)]
mod native_release_trace_tests {
    use super::*;

    #[test]
    fn release_trace_does_not_poll_unrelated_movie_plane() {
        for trace in [false, true] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let saves = std::env::temp_dir().join(format!(
                "cs2-movie-release-trace-{}-{trace}", std::process::id(),
            ));
            let mut player = crate::HeadlessPlayer::open_with_save_root(root, saves).unwrap();
            player.data_services.story_trace = trace;
            player.movie_resources.insert(22, "movie.int/OPmovie.mpg".into());
            player.movie_playbacks.insert(22, 1);

            // A different plane has an error ready for the normal event-loop
            // poll. No worker, decoder, media file or platform device is used.
            let mut plane = player.movie_host.fork_movie_player();
            let (commands, _command_receiver) = mpsc::channel();
            let (finished_sender, finished) = mpsc::channel();
            finished_sender.send(Err(error("independent plane failed"))).unwrap();
            plane.active.insert(7, ActiveMovie {
                commands, decoders: Arc::default(), finished,
                last_time: Arc::new(AtomicU64::new(0.0f64.to_bits())),
                looped: false, thread: None, stop: None,
            });
            player.movie_host.planes.movies.insert(99, crate::movie_plane::PlaneMovie {
                target: 99, kind: crate::movie_plane::PlaneMovieKind::Movie,
                at: [0.; 3], size: [1.; 2], player: Box::new(plane),
            });

            player.with_host(|host| {
                assert_eq!(host.control_movie_native(268, &22u32.to_le_bytes())?,
                    cs2_script::NativeReturn::Value(1));
                Ok(())
            }).unwrap();
            assert!(!player.movie_resources.contains_key(&22));
            assert!(player.movie_host.planes.movies[&99].player.active.contains_key(&7));
            // The real poll still receives the failure; diagnostics never
            // consume it early or turn a successful release into an error.
            assert!(player.movie_host.poll().is_err());
        }
    }

    #[test]
    fn movie_native_pause_and_stop_wait_once_for_their_worker() -> anyhow::Result<()> {
        use cs2_script::NativeReturn;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let saves = crate::tests::TempDir::new();
        let mut player = crate::HeadlessPlayer::open_with_save_root(root, &saves.0)?;
        player.enable_host_async_images();
        player.movie_resources.insert(22, "fixture.mpg".into());
        player.movie_playbacks.insert(22, 1);
        let (commands, receiver) = mpsc::channel();
        let (finished_sender, finished) = mpsc::channel();
        player.movie_host.active.insert(1, ActiveMovie {
            commands, decoders: Arc::default(), finished,
            last_time: Arc::new(AtomicU64::new(0.25f64.to_bits())),
            looped: false, thread: None, stop: None,
        });
        let frame = Arc::new(MovieFrame {
            width: 1, height: 1, presentation_time: 0.25, rgba: Arc::from([10, 20, 30, 255]),
        });
        let surface = player.movie_host.frame_surface();
        surface.present(1, frame.clone())?;
        let args = 22u32.to_le_bytes();
        player.with_host(|host| {
            assert_eq!(host.control_movie_native(1083, &args)?, NativeReturn::Retry);
            let MovieCommand::Pause(true, acknowledge) = receiver.try_recv()? else {
                anyhow::bail!("movie worker did not receive pause");
            };
            assert_eq!(host.control_movie_native(1083, &args)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
            acknowledge.send(Ok(()))?;
            assert_eq!(host.control_movie_native(1083, &args)?, NativeReturn::Value(1));

            assert_eq!(host.control_movie_native(267, &args)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv()?, MovieCommand::Stop));
            assert_eq!(host.control_movie_native(267, &args)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
            finished_sender.send(Ok(()))?;
            assert_eq!(host.control_movie_native(267, &args)?, NativeReturn::Value(1));
            assert_eq!(host.control_movie_native(269, &args)?, NativeReturn::Value(0));
            assert!(host.data_services.movie_controls.is_empty());
            Ok(())
        })?;
        let (owner, retained) = surface.latest()?.ok_or_else(|| error("stopped movie lost its frame"))?;
        assert_eq!(owner, 1);
        assert!(Arc::ptr_eq(&retained, &frame));
        assert!(!player.movie_host.replay_finished_naturally(1));
        Ok(())
    }

    #[test]
    fn movie_native_release_discards_plane_after_worker_failure() -> anyhow::Result<()> {
        use cs2_script::NativeReturn;

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let saves = crate::tests::TempDir::new();
        let mut player = crate::HeadlessPlayer::open_with_save_root(root, &saves.0)?;
        player.enable_host_async_images();
        let handle = 22u32;
        let playback = 1;
        player.movie_resources.insert(handle, "fixture.mpg".into());
        player.movie_playbacks.insert(handle, playback);
        let mut plane = player.movie_host.fork_movie_player();
        let (commands, receiver) = mpsc::channel();
        let (finished_sender, finished) = mpsc::channel();
        plane.active.insert(playback, ActiveMovie {
            commands, decoders: Arc::default(), finished,
            last_time: Arc::new(AtomicU64::new(0.25f64.to_bits())),
            looped: false, thread: None, stop: None,
        });
        let surface = plane.frame_surface();
        surface.present(playback, Arc::new(MovieFrame {
            width: 1, height: 1, presentation_time: 0.25, rgba: Arc::from([10, 20, 30, 255]),
        }))?;
        player.movie_host.planes.movies.insert(handle, crate::movie_plane::PlaneMovie {
            target: 99, kind: crate::movie_plane::PlaneMovieKind::Movie,
            at: [0.; 3], size: [1.; 2], player: Box::new(plane),
        });
        let args = handle.to_le_bytes();
        player.with_host(|host| {
            assert_eq!(host.control_movie_native(268, &args)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv()?, MovieCommand::Stop));
            assert_eq!(host.control_movie_native(268, &args)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert!(surface.retained_frame()?.is_some());

            finished_sender.send(Err(error("movie device close failed")))?;
            assert!(host.control_movie_native(268, &args).is_err());
            assert!(host.data_services.movie_controls.is_empty());
            assert_eq!(host.control_movie_native(268, &args)?, NativeReturn::Value(1));
            assert_eq!(host.control_movie_native(268, &0u32.to_le_bytes())?, NativeReturn::Value(0));
            Ok(())
        })?;
        assert!(surface.retained_frame()?.is_none());
        assert!(!player.movie_host.is_plane_movie(handle));
        assert!(!player.movie_resources.contains_key(&handle));
        assert!(!player.movie_playbacks.contains_key(&handle));
        Ok(())
    }

    #[test]
    fn movie_native_probe_waits_for_the_previous_worker_and_freezes_the_request() -> anyhow::Result<()> {
        use cs2_script::{NativeReturn, Vm};

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let saves = crate::tests::TempDir::new();
        let mut player = crate::HeadlessPlayer::open_with_save_root(root, &saves.0)?;
        player.enable_host_async_images();
        let (opened_sender, opened) = mpsc::channel();
        player.movie_host = MpegMovieHost::new(move |name| {
            let _ = opened_sender.send(name.to_owned());
            Err(RuntimeError::ResourceNotFound(name.to_owned()))
        });
        player.movie_resources.insert(22, "old.mpg".into());
        player.movie_playbacks.insert(22, 1);
        let (commands, receiver) = mpsc::channel();
        let (finished_sender, finished) = mpsc::channel();
        player.movie_host.active.insert(1, ActiveMovie {
            commands, decoders: Arc::default(), finished,
            last_time: Arc::new(AtomicU64::new(f64::NAN.to_bits())),
            looped: false, thread: None, stop: None,
        });
        let mut vm = Vm::new();
        vm.bind_external(vec![0; 64])?;
        let address = 0x8000_0000u32;
        let args = address.to_le_bytes();
        vm.write(address, b"movie.int/frozen.mpg\0")?;
        player.with_host(|host| {
            assert_eq!(host.load_movie_native(&args, &mut vm)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv()?, MovieCommand::Stop));
            vm.write(address, b"movie.int/changed.mpg\0")?;
            assert_eq!(host.load_movie_native(&args, &mut vm)?, NativeReturn::Retry);
            assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert!(matches!(opened.try_recv(), Err(mpsc::TryRecvError::Empty)));
            finished_sender.send(Ok(()))?;

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let result = host.load_movie_native(&args, &mut vm)?;
                if result != NativeReturn::Retry {
                    assert_eq!(result, NativeReturn::Value(0));
                    break;
                }
                anyhow::ensure!(Instant::now() < deadline, "movie probe never completed");
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(opened.try_recv()?, "movie.int/frozen.mpg");
            assert!(matches!(opened.try_recv(), Err(mpsc::TryRecvError::Empty)));
            Ok(())
        })?;
        assert!(player.movie_resources.is_empty());
        assert!(player.movie_playbacks.is_empty());
        Ok(())
    }

    #[test]
    fn movie_first_frame_ticket_owns_startup_errors_and_reaps_the_worker() -> anyhow::Result<()> {
        for fail in [false, true] {
            let mut host = MpegMovieHost::new(|_| unreachable!());
            let (commands, command_receiver) = mpsc::channel();
            let (started, response) = mpsc::channel();
            let (finished_sender, finished) = mpsc::channel();
            host.active.insert(1, ActiveMovie {
                commands, decoders: Arc::default(), finished,
                last_time: Arc::new(AtomicU64::new(f64::NAN.to_bits())),
                looped: false, thread: None, stop: None,
            });
            let owner = Arc::new(());
            host.awaiting_first_frame = Some((1, Arc::downgrade(&owner)));
            let mut ticket = MovieStartTicket {
                state: Some(PlaybackState { handle: 1, resource: "fixture.mpg".into(), looped: false, paused: false }),
                response, deadline: Instant::now() + START_TIMEOUT, failure: None, _owner: owner,
            };
            assert!(host.poll_play(&mut ticket)?.is_none());
            if fail {
                started.send(Err(error("first frame decode failed")))?;
                finished_sender.send(Err(error("independent worker completion")))?;
                host.poll()?;
                assert!(host.active.contains_key(&1));
                let Err(cause) = host.poll_play(&mut ticket) else { anyhow::bail!("movie start error was lost") };
                assert!(cause.to_string().contains("first frame decode failed"));
                assert!(matches!(command_receiver.try_recv()?, MovieCommand::Stop));
                assert!(!host.active.contains_key(&1));
                assert!(!host.completed.contains_key(&1));
            } else {
                started.send(Ok(()))?;
                finished_sender.send(Ok(()))?;
                host.poll()?;
                assert!(host.active.contains_key(&1));
                assert_eq!(host.poll_play(&mut ticket)?.unwrap().handle, 1);
                assert!(host.finished(1)?);
                assert!(host.replay_finished_naturally(1));
            }
        }
        Ok(())
    }

    #[test]
    fn movie_plane_owned_load_retries_after_teardown_for_direct_and_queued_commands() -> anyhow::Result<()> {
        use cs2_script::{Host, NativeReturn, Vm};

        for queued in [false, true] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let saves = crate::tests::TempDir::new();
            let mut player = crate::HeadlessPlayer::open_with_save_root(root, &saves.0)?;
            player.enable_host_async_images();
            let (opened_sender, opened) = mpsc::channel();
            player.movie_host = MpegMovieHost::new(move |name| {
                let _ = opened_sender.send(name.to_owned());
                Err(RuntimeError::ResourceNotFound(name.to_owned()))
            });
            let mut vm = Vm::new();
            vm.bind_external(vec![0; 128])?;
            let address = 0x8000_0010u32;
            let target = player.with_host(|host| {
                Ok(host.create_task_object(2, host.execution.current_task_id, b"movie plane", b"")?)
            })?;
            let mut plane = player.movie_host.fork_movie_player();
            let (commands, receiver) = mpsc::channel();
            let (finished_sender, finished) = mpsc::channel();
            plane.active.insert(1, ActiveMovie {
                commands, decoders: Arc::default(), finished,
                last_time: Arc::new(AtomicU64::new(f64::NAN.to_bits())),
                looped: false, thread: None, stop: None,
            });
            player.movie_host.planes.movies.insert(22, crate::movie_plane::PlaneMovie {
                target, kind: crate::movie_plane::PlaneMovieKind::Movie,
                at: [0.; 3], size: [1.; 2], player: Box::new(plane),
            });
            player.movie_resources.insert(22, "movie.int/old.mpg".into());
            player.movie_playbacks.insert(22, 1);
            let args = if queued {
                vm.write(address + 12, b"movie.int/frozen.mpg\0")?;
                [target, 43, 0, address].into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>()
            } else {
                vm.write(address, b"movie.int/frozen.mpg\0")?;
                [target, address].into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>()
            };
            player.with_host(|host| {
                if queued {
                    assert_eq!(host.call(70, &args, &mut vm)?, NativeReturn::Value(1));
                    assert!(!host.update_task_command_buffers(target, 4096)?);
                } else {
                    assert_eq!(host.call(701, &args, &mut vm)?, NativeReturn::Retry);
                }
                assert!(matches!(receiver.try_recv()?, MovieCommand::Stop));
                vm.write(address + if queued { 12 } else { 0 }, b"movie.int/changed.mpg\0")?;
                if queued {
                    assert!(!host.update_task_command_buffers(target, 4096)?);
                } else {
                    assert_eq!(host.call(701, &args, &mut vm)?, NativeReturn::Retry);
                }
                assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));
                assert!(matches!(opened.try_recv(), Err(mpsc::TryRecvError::Empty)));
                assert!(host.media.movie_resources.contains_key(&22));
                finished_sender.send(Ok(()))?;

                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let done = if queued {
                        host.update_task_command_buffers(target, 4096)?
                    } else {
                        match host.call(701, &args, &mut vm)? {
                            NativeReturn::Continue => true,
                            NativeReturn::Retry => false,
                            other => anyhow::bail!("unexpected movie plane load return: {other:?}"),
                        }
                    };
                    if done { break; }
                    anyhow::ensure!(Instant::now() < deadline, "movie plane probe never completed");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(opened.try_recv()?, "movie.int/frozen.mpg");
                assert!(matches!(opened.try_recv(), Err(mpsc::TryRecvError::Empty)));
                Ok(())
            })?;
            assert!(player.movie_host.planes.pending_loads.is_empty());
            assert!(player.movie_resources.is_empty());
            assert!(player.movie_playbacks.is_empty());
            assert!(!player.scene_nodes[&target].initialized);
        }
        Ok(())
    }
}

impl MpegMovieHost {
    pub fn new(resolve: impl Fn(&str) -> RuntimeResult<Vec<u8>> + Send + Sync + 'static) -> Self {
        Self::with_ffmpeg(
            resolve,
            discover_ffmpeg().unwrap_or_else(|| PathBuf::from("ffmpeg")),
        )
    }

    pub fn with_ffmpeg(
        resolve: impl Fn(&str) -> RuntimeResult<Vec<u8>> + Send + Sync + 'static,
        ffmpeg: impl Into<PathBuf>,
    ) -> Self {
        Self::with_reader_and_ffmpeg(
            move |name| {
                resolve(name).map(|bytes| Box::new(Cursor::new(bytes)) as Box<dyn Read + Send>)
            },
            ffmpeg,
        )
    }

    /// A streaming resource resolver avoids allocating an entire movie in RAM.
    /// Input is copied in 64 KiB chunks into an owned seekable host cache.
    pub fn with_reader(
        resolve: impl Fn(&str) -> RuntimeResult<Box<dyn Read + Send>> + Send + Sync + 'static,
    ) -> Self {
        Self::with_reader_and_ffmpeg(
            resolve,
            discover_ffmpeg().unwrap_or_else(|| PathBuf::from("ffmpeg")),
        )
    }

    pub fn with_reader_and_ffmpeg(
        resolve: impl Fn(&str) -> RuntimeResult<Box<dyn Read + Send>> + Send + Sync + 'static,
        ffmpeg: impl Into<PathBuf>,
    ) -> Self {
        Self {
            resolve: Arc::new(resolve),
            loaded: None,
            ffmpeg: ffmpeg.into(),
            next_handle: 1,
            active: HashMap::new(),
            awaiting_first_frame: None,
            completed: HashMap::new(),
            surface: Arc::new(MovieFrameSurface::default()),
            presenter: None,
            audio: Arc::new(crate::movie_audio::SystemMovieAudio),
            enabled: true,
            volume: Arc::new(AtomicU32::new(100)),
            host_paused: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "android")]
            android_resources: None,
            planes: crate::movie_plane::MoviePlanes::default(),
        }
    }

    pub fn from_resources(resources: &ResourceIndex) -> Self {
        let resources = Arc::new(resources.clone());
        #[cfg(target_os = "android")]
        let indexed = resources.clone();
        let host = Self::with_reader(move |name| {
            let opened = resources.open_routed_media(
                name, Some(ResourceMode::LooseFirst), crate::media_input::MAX_MOVIE_BYTES,
            )?.ok_or_else(|| RuntimeError::ResourceNotFound(name.to_owned()))??;
            Ok(Box::new(opened) as Box<dyn Read + Send>)
        });
        #[cfg(target_os = "android")]
        {
            let mut host = host;
            host.android_resources = Some(indexed);
            host
        }
        #[cfg(not(target_os = "android"))]
        {
            host
        }
    }

    pub fn set_presenter(&mut self, presenter: Arc<dyn MovieFramePresenter>) {
        self.presenter = Some(presenter);
    }

    pub fn set_audio_factory(&mut self, audio: Arc<dyn MovieAudioFactory>) {
        self.audio = audio;
    }

    /// App suspension preserves the script's own pause state and every PTS
    /// cursor. Signal all independent movie planes before awaiting controls.
    pub fn set_host_paused(&mut self, paused: bool) -> RuntimeResult<()> {
        self.begin_host_pause(paused)?.wait()
    }

    pub(super) fn begin_host_pause(&mut self, paused: bool) -> RuntimeResult<MovieHostPauseTicket> {
        self.poll()?;
        let mut ticket = MovieHostPauseTicket {
            responses: Vec::new(),
            error: None,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        };
        self.queue_host_pause(paused, &mut ticket);
        Ok(ticket)
    }

    fn queue_host_pause(&mut self, paused: bool, ticket: &mut MovieHostPauseTicket) {
        self.host_paused.store(paused, Ordering::Release);
        for movie in self.planes.movies.values_mut() {
            movie.player.queue_host_pause(paused, ticket);
        }
        for playback in self.active.values().filter(|playback| playback.stop.is_none()
            && playback.thread.as_ref().is_none_or(|worker| !worker.is_finished()))
        {
            let (sender, receiver) = mpsc::sync_channel(1);
            if playback.send_command(MovieCommand::HostPause(sender)).is_ok()
            {
                ticket.responses.push(receiver);
            } else {
                ticket.error.get_or_insert_with(|| error("movie worker stopped during host pause"));
            }
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub(super) fn synchronize_idle_host_pause(&self, player: &Self) {
        player.host_paused.store(self.host_paused.load(Ordering::Acquire), Ordering::Release);
    }

    pub(super) fn host_is_paused(&self) -> bool {
        self.host_paused.load(Ordering::Acquire)
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Gain is applied to PCM before device submission. Zero gain still
    /// consumes samples and advances the real device clock.
    pub fn set_volume(&mut self, percent: i32) {
        self.volume
            .store(percent.clamp(0, 100) as u32, Ordering::Release);
    }

    pub fn volume(&self) -> u32 {
        self.volume.load(Ordering::Acquire)
    }

    pub fn set_display_rectangle(&mut self, rectangle: [i32; 4]) -> RuntimeResult<()> {
        *self
            .surface
            .rectangle
            .lock()
            .map_err(|_| error("movie display rectangle was poisoned"))? = Some(rectangle);
        Ok(())
    }

    pub fn set_game_drawing(&mut self, enabled: bool) {
        self.surface.game_drawing.store(enabled, Ordering::Release);
        self.surface.visible.store(!enabled, Ordering::Release);
    }

    pub fn duration_millis(&self) -> RuntimeResult<u32> {
        let seconds = self
            .loaded
            .as_ref()
            .and_then(|movie| movie.metadata.duration_seconds)
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .ok_or_else(|| error("movie duration is unavailable from container metadata"))?;
        let millis = (seconds * 1000.0).trunc();
        if millis >= u64::MAX as f64 {
            return Err(error(
                "movie duration exceeds the supported DWORD conversion range",
            ));
        }
        Ok(millis as u64 as u32)
    }

    /// Native 270 targets this host's current desktop window/surface.
    pub fn show_on_window(&self) {
        self.surface.visible.store(
            !self.surface.game_drawing.load(Ordering::Acquire),
            Ordering::Release,
        );
    }

    pub fn stop_preserving_frame(&mut self, handle: u64) -> RuntimeResult<()> {
        let time = self.presentation_time(handle)?;
        let frame = self
            .surface
            .retained_frame()?
            .filter(|(owner, _)| *owner == handle);
        let result = self.release(handle);
        self.preserve_stopped_frame(handle, frame.map(|(_, frame)| frame), time, result)
    }

    fn preserve_stopped_frame(
        &mut self, handle: u64, frame: Option<Arc<MovieFrame>>, time: Option<f64>, result: RuntimeResult<()>,
    ) -> RuntimeResult<()> {
        let restored = frame.map_or(Ok(()), |frame| {
            self.surface.present(handle, frame)?;
            self.show_on_window();
            Ok(())
        });
        let result = result.and(restored);
        self.completed.insert(
            handle,
            Completion {
                result: result.as_ref().map(|_| ()).map_err(ToString::to_string),
                last_time: time,
                natural: false,
            },
        );
        result
    }

    pub(super) fn begin_stop_preserving_frame(&mut self, handle: u64) -> RuntimeResult<()> {
        let time = self.presentation_time(handle)?;
        let frame = self.surface.retained_frame()?
            .filter(|(owner, _)| *owner == handle).map(|(_, frame)| frame);
        let playback = self.active.get_mut(&handle)
            .ok_or_else(|| error("movie stop lost its active playback"))?;
        if playback.stop.is_none() {
            playback.stop = Some(PendingMovieStop {
                frame, time, deadline: Instant::now() + CONTROL_TIMEOUT, timed_out: false,
            });
            let _ = playback.send_command(MovieCommand::Stop);
        }
        Ok(())
    }

    /// Request teardown of this movie player only. Existing stop tickets
    /// already notified their worker and only need to discard any retained frame.
    pub(super) fn begin_unload(&mut self) -> bool {
        for playback in self.active.values_mut() {
            if let Some(stop) = &mut playback.stop {
                stop.frame = None;
            } else {
                playback.stop = Some(PendingMovieStop {
                    frame: None, time: None, deadline: Instant::now() + CONTROL_TIMEOUT, timed_out: false,
                });
                let _ = playback.send_command(MovieCommand::Stop);
            }
        }
        !self.active.is_empty()
    }

    pub(super) fn poll_unload(&mut self) -> bool {
        self.begin_unload();
        let completed = self.active.iter_mut().filter_map(|(&handle, playback)| {
            Self::try_finished(playback).map(|result| (handle, result))
        }).collect::<Vec<_>>();
        for (handle, result) in completed {
            self.finish_stop(handle, result);
        }
        self.active.is_empty()
    }

    pub(super) fn replay_finished_naturally(&self, handle: u64) -> bool {
        self.completed.get(&handle).is_some_and(|entry| entry.natural && entry.result.is_ok())
    }

    pub fn frame_surface(&self) -> Arc<MovieFrameSurface> {
        self.surface.clone()
    }

    pub(super) fn replay_playback_sample(&self, handle: u64) -> RuntimeResult<Option<(bool, Option<f64>)>> {
        let Some(playback) = self.active.get(&handle) else {
            return Ok(None);
        };
        let decoded = self.surface.retained_frame()?
            .filter(|(owner, _)| *owner == handle)
            .map(|(_, frame)| frame.presentation_time);
        Ok(Some((playback.looped, decoded)))
    }

    pub fn decoder_path(&self) -> &Path {
        &self.ffmpeg
    }

    pub fn native_android_decoder_available() -> bool {
        #[cfg(target_os = "android")]
        {
            crate::movie_android::available()
        }
        #[cfg(not(target_os = "android"))]
        {
            false
        }
    }

    pub fn probe_path(&self) -> PathBuf {
        probe_path(&self.ffmpeg)
    }

    pub fn loaded_metadata(&self) -> Option<(&str, &MovieMetadata)> {
        self.loaded
            .as_ref()
            .map(|movie| (movie.resource.as_str(), &movie.metadata))
    }

    pub fn loaded_has_audio(&self) -> Option<bool> {
        self.loaded.as_ref().map(|movie| movie.has_audio)
    }

    pub fn loaded_format(&self) -> Option<MovieFormat> {
        self.loaded.as_ref().map(|movie| movie.format)
    }

    /// Poll from the formal event loop even when no script asks `finished`.
    pub fn poll(&mut self) -> RuntimeResult<()> {
        self.poll_retiring_planes()?;
        for movie in self.planes.movies.values_mut() {
            movie.player.poll()?;
        }
        let awaiting = self.awaiting_first_frame.as_ref().map(|(handle, owner)| (*handle, owner.strong_count() != 0));
        if let Some((handle, false)) = awaiting {
            self.discard_start(handle);
        }
        let completed = self
            .active
            .iter_mut()
            .filter_map(|(&handle, playback)| {
                if awaiting == Some((handle, true)) && playback.stop.is_none() { return None; }
                Self::try_finished(playback).map(|result| (handle, result))
            })
            .collect::<Vec<_>>();
        let mut first_error = None;
        for (handle, result) in completed {
            if self.active[&handle].stop.is_some() {
                self.finish_stop(handle, result);
                continue;
            }
            let last_time = self.presentation_time(handle)?;
            self.active.remove(&handle); // Drop joins and cancels any decoder.
            if let Err(cause) = &result {
                first_error.get_or_insert_with(|| cause.to_string());
            }
            self.completed.insert(
                handle,
                Completion {
                    result: result.map_err(|cause| cause.to_string()),
                    last_time,
                    natural: true,
                },
            );
        }
        if let Some((handle, false)) = awaiting && !self.active.contains_key(&handle) {
            self.completed.remove(&handle);
            self.awaiting_first_frame = None;
        }
        first_error.map_or(Ok(()), |cause| Err(error(cause)))
    }

    fn try_finished(playback: &mut ActiveMovie) -> Option<RuntimeResult<()>> {
        if playback.thread.as_ref().is_some_and(|worker| !worker.is_finished()) {
            if let Some(stop) = &mut playback.stop && Instant::now() >= stop.deadline && !stop.timed_out {
                playback.decoders.cancel();
                stop.timed_out = true;
            }
            return None;
        }
        match playback.finished.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(error("movie worker exited without a completion result"))),
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }

    fn finish_stop(&mut self, handle: u64, result: RuntimeResult<()>) {
        let Some(stop) = self.active.get_mut(&handle).and_then(|playback| playback.stop.take()) else { return };
        let Some(mut playback) = self.active.remove(&handle) else { return };
        let panicked = playback.thread.take().is_some_and(|worker| worker.join().is_err());
        let clear = self.clear_playback_surface(handle);
        let result = if panicked {
            Err(error("movie worker panicked during release"))
        } else if stop.timed_out {
            Err(error("movie stop did not complete: timed out waiting on channel"))
        } else { result };
        let _ = self.preserve_stopped_frame(handle, stop.frame, stop.time, result.and(clear));
    }

    pub fn release(&mut self, handle: u64) -> RuntimeResult<()> {
        let mut result = Ok(());
        if let Some(mut playback) = self.active.remove(&handle) {
            let mut completion = playback.finished.try_recv().ok();
            if completion.is_none() {
                if playback.stop.is_none() { let _ = playback.send_command(MovieCommand::Stop); }
                completion = match playback.finished.recv_timeout(CONTROL_TIMEOUT) {
                    Ok(completion) => Some(completion),
                    Err(cause) => {
                        playback.decoders.cancel();
                        Some(Err(error(format!("movie stop did not complete: {cause}"))))
                    }
                };
            }
            if let Some(worker) = playback.thread.take()
                && worker.join().is_err()
            {
                result = Err(error("movie worker panicked during release"));
            }
            // In particular, a device reset/close failure is not hidden by
            // an intentional stop request.
            if let Some(completion) = completion {
                result = result.and(completion);
            }
        }
        if let Some(completed) = self.completed.remove(&handle) {
            result = result.and(completed.result.map_err(error));
        }
        result.and(self.clear_playback_surface(handle))
    }

    fn clear_playback_surface(&mut self, handle: u64) -> RuntimeResult<()> {
        let current_surface = self.surface.retained_frame()?
            .is_some_and(|(owner, _)| owner == handle);
        let surface_result = self.surface.clear(handle);
        if self
            .planes
            .exclusive_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.playback == handle)
        {
            self.planes.exclusive_snapshot = None;
        }
        if current_surface {
            self.surface.visible.store(false, Ordering::Release);
            self.planes.exclusive_pixels = None;
        }
        surface_result
    }

    pub fn unload(&mut self) -> RuntimeResult<()> {
        self.awaiting_first_frame = None;
        let handles = self
            .active
            .keys()
            .chain(self.completed.keys())
            .copied()
            .collect::<Vec<_>>();
        let mut first = None;
        for handle in handles {
            if let Err(cause) = self.release(handle) {
                first.get_or_insert(cause);
            }
        }
        self.loaded = None;
        self.planes.exclusive_snapshot = None;
        self.planes.exclusive_pixels = None;
        self.surface.visible.store(false, Ordering::Release);
        self.surface.game_drawing.store(false, Ordering::Release);
        *self
            .surface
            .rectangle
            .lock()
            .map_err(|_| error("movie display rectangle was poisoned"))? = None;
        self.volume.store(100, Ordering::Release);
        first.map_or(Ok(()), Err)
    }

    pub(super) fn fork_movie_player(&self) -> Self {
        let resolver = self.resolve.clone();
        let mut player =
            Self::with_reader_and_ffmpeg(move |name| resolver(name), self.ffmpeg.clone());
        player.audio = self.audio.clone();
        player
            .host_paused
            .store(self.host_paused.load(Ordering::Acquire), Ordering::Release);
        #[cfg(target_os = "android")]
        {
            player.android_resources = self.android_resources.clone();
        }
        player
    }

    fn presentation_time(&self, handle: u64) -> RuntimeResult<Option<f64>> {
        if let Some(time) = self.surface.presented_time(handle)? {
            return Ok(Some(time));
        }
        Ok(self
            .active
            .get(&handle)
            .and_then(|playback| {
                let value = f64::from_bits(playback.last_time.load(Ordering::Acquire));
                value.is_finite().then_some(value)
            })
            .or_else(|| {
                self.completed
                    .get(&handle)
                    .and_then(|completion| completion.last_time)
            }))
    }

    pub(super) fn pause_active_playback(&mut self, handle: u64, paused: bool) -> RuntimeResult<bool> {
        if self.finished(handle)? {
            return Ok(false);
        }
        match self.send_pause(handle, paused) {
            Ok(()) => Ok(true),
            Err(_) if self.finished(handle)? => Ok(false),
            Err(cause) => Err(cause),
        }
    }

    pub(super) fn set_playback_rate(&mut self, rate_percent: u32) {
        // A rejected zero rate leaves the DirectShow graph's rate unchanged.
        if let Some(movie) = self.loaded.as_ref().filter(|_| rate_percent != 0) {
            movie.rate_percent.store(rate_percent, Ordering::Release);
        }
    }

    pub(super) fn begin_pause(&self, handle: u64, paused: bool) -> RuntimeResult<MoviePauseTicket> {
        let playback = self
            .active
            .get(&handle)
            .ok_or_else(|| error(format!("movie handle {handle} is not active")))?;
        let (acknowledge, response) = mpsc::sync_channel(1);
        playback
            .send_command(MovieCommand::Pause(paused, acknowledge))
            .map_err(|_| error("movie worker stopped before pause"))?;
        Ok(MoviePauseTicket { response, deadline: Instant::now() + CONTROL_TIMEOUT })
    }

    pub(super) fn poll_pause(
        &mut self, handle: u64, ticket: &MoviePauseTicket,
    ) -> RuntimeResult<Option<bool>> {
        let result = match ticket.response.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) if Instant::now() < ticket.deadline => return Ok(None),
            Err(mpsc::TryRecvError::Empty) => Err(error("movie pause was not acknowledged: timed out waiting on channel")),
            Err(mpsc::TryRecvError::Disconnected) => Err(error("movie pause was not acknowledged: channel is empty and sending half is closed")),
        };
        match result {
            Ok(()) => Ok(Some(true)),
            Err(_) if self.finished(handle)? => Ok(Some(false)),
            Err(cause) => Err(cause),
        }
    }

    fn send_pause(&self, handle: u64, paused: bool) -> RuntimeResult<()> {
        self.begin_pause(handle, paused)?.response
            .recv_timeout(CONTROL_TIMEOUT)
            .map_err(|cause| error(format!("movie pause was not acknowledged: {cause}")))?
    }
}

impl MpegMovieHost {
    pub fn play_count(
        &mut self,
        request: MovieRequest,
        count: u32,
    ) -> RuntimeResult<PlaybackState> {
        self.poll()?;
        if self
            .loaded
            .as_ref()
            .is_none_or(|movie| movie.resource != request.resource)
        {
            match self.load(request.clone())? {
                MovieLoadResult::Ready(_) => {}
                MovieLoadResult::Missing => {
                    return Err(RuntimeError::ResourceNotFound(request.resource));
                }
                MovieLoadResult::Disabled => {
                    return Err(error("movie has no supported video dimensions"));
                }
            }
        }
        // This surface is one movie plane. Replace the previous playback
        // explicitly instead of allowing two decoders to race to overwrite it.
        let handles = self.active.keys().copied().collect::<Vec<_>>();
        for handle in handles {
            self.release(handle)?;
        }
        let (state, playback, started) = self.spawn_playback(request, count)?;
        match started.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => {
                self.active.insert(state.handle, playback);
                self.show_on_window();
                Ok(state)
            }
            Ok(Err(cause)) => {
                drop(playback);
                self.surface.clear(state.handle)?;
                Err(cause)
            }
            Err(cause) => {
                drop(playback);
                self.surface.clear(state.handle)?;
                Err(error(format!("movie did not decode/publish its first frame: {cause}")))
            }
        }
    }

    pub(super) fn begin_play(
        &mut self, request: MovieRequest, count: u32,
    ) -> RuntimeResult<MovieStartTicket> {
        if !self.active.is_empty() {
            return Err(error("movie startup requires an idle surface"));
        }
        let (state, playback, response) = self.spawn_playback(request, count)?;
        let owner = Arc::new(());
        self.awaiting_first_frame = Some((state.handle, Arc::downgrade(&owner)));
        self.active.insert(state.handle, playback);
        Ok(MovieStartTicket { state: Some(state), response, deadline: Instant::now() + START_TIMEOUT,
            failure: None, _owner: owner })
    }

    pub(super) fn ready_for_start(&mut self) -> RuntimeResult<bool> {
        self.poll()?;
        Ok(self.active.is_empty())
    }

    pub(super) fn poll_play(&mut self, ticket: &mut MovieStartTicket) -> RuntimeResult<Option<PlaybackState>> {
        let handle = ticket.state.as_ref().ok_or_else(|| error("movie start ticket already completed"))?.handle;
        if ticket.failure.is_none() {
            let acknowledgement = match ticket.response.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < ticket.deadline => return Ok(None),
                Err(mpsc::TryRecvError::Empty) => Err(error("movie did not decode/publish its first frame: timed out waiting on channel")),
                Err(mpsc::TryRecvError::Disconnected) => Err(error("movie did not decode/publish its first frame: channel is empty and sending half is closed")),
            };
            if acknowledgement.is_ok() && self.active.get(&handle).is_some_and(|playback| playback.stop.is_none()) {
                self.awaiting_first_frame = None;
                self.show_on_window();
                return Ok(ticket.state.take());
            }
            ticket.failure = Some(acknowledgement.err().unwrap_or_else(|| error("movie was stopped before start completed")));
            self.discard_start(handle);
        }
        if let Some(result) = self.active.get_mut(&handle).and_then(Self::try_finished) {
            self.finish_stop(handle, result);
        }
        if self.active.contains_key(&handle) { return Ok(None); }
        self.awaiting_first_frame = None;
        self.completed.remove(&handle);
        Err(ticket.failure.take().unwrap_or_else(|| error("movie startup failed")))
    }

    fn discard_start(&mut self, handle: u64) {
        let Some(playback) = self.active.get_mut(&handle) else { return };
        if playback.stop.is_none() {
            playback.stop = Some(PendingMovieStop {
                frame: None, time: None, deadline: Instant::now() + CONTROL_TIMEOUT, timed_out: false,
            });
            let _ = playback.send_command(MovieCommand::Stop);
        }
        if !playback.decoders.cancelled.load(Ordering::Acquire) { playback.decoders.cancel(); }
    }

    fn spawn_playback(
        &mut self, request: MovieRequest, count: u32,
    ) -> RuntimeResult<(PlaybackState, ActiveMovie, mpsc::Receiver<RuntimeResult<()>>)> {
        let movie = self.loaded.as_ref().filter(|movie| movie.resource == request.resource).cloned()
            .ok_or_else(|| error("movie startup has no matching loaded resource"))?;
        #[cfg(target_os = "android")]
        let mut movie = movie;
        self.show_on_window();
        let handle = self.next_handle;
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .ok_or_else(|| error("movie handle space exhausted"))?;
        let decoders = Arc::new(DecoderGroup::default());
        let worker_decoders = decoders.clone();
        let (commands, command_receiver) = mpsc::channel();
        let (started_sender, started_receiver) = mpsc::sync_channel(1);
        let (finished_sender, finished) = mpsc::channel();
        let last_time = Arc::new(AtomicU64::new(f64::NAN.to_bits()));
        let worker_last_time = last_time.clone();
        let ffmpeg = self.ffmpeg.clone();
        let surface = self.surface.clone();
        let presenter = self.presenter.clone();
        let audio = self.audio.clone();
        let volume = self.volume.clone();
        let host_paused = self.host_paused.clone();
        let looped = count == 0 || count == u32::MAX;
        let muted = request.muted;
        #[cfg(target_os = "android")]
        {
            let trace = Arc::new(crate::movie_android::MovieTrace::new(movie.trace.load, handle));
            trace.event("play", format_args!("resource={:?} count={count} muted={muted}", movie.resource));
            *surface.trace.lock().map_err(|_| error("movie trace lock was poisoned"))? = Some(trace.clone());
            movie.trace = trace;
        }
        let worker = thread::Builder::new()
            .name(format!("cs2-movie-{handle}"))
            .spawn(move || {
                let mut started = Some(started_sender);
                let result = (|| {
                    let mut remaining = count;
                    loop {
                        let keep_playing = run_iteration(
                            handle,
                            &movie,
                            &ffmpeg,
                            muted,
                            &audio,
                            &volume,
                            &host_paused,
                            &command_receiver,
                            &worker_decoders,
                            &surface,
                            presenter.as_deref(),
                            &worker_last_time,
                            &mut started,
                        )?;
                        if !keep_playing {
                            return Ok("stopped");
                        }
                        if !looped {
                            remaining = remaining.saturating_sub(1);
                            if remaining == 0 {
                                return Ok("completed");
                            }
                        }
                    }
                })();
                if let Some(started) = started {
                    let message = result
                        .as_ref()
                        .err()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "movie ended before decoding its first frame".into());
                    let _ = started.send(Err(error(message)));
                }
                #[cfg(target_os = "android")]
                match &result {
                    Ok(reason) => movie.trace.event("end", format_args!("reason={reason}")),
                    Err(cause) => movie.trace.event("end", format_args!("reason=error error={cause:?}")),
                }
                let _ = finished_sender.send(result.map(|_| ()));
            })
            .map_err(|cause| error(format!("start movie worker: {cause}")))?;
        let playback = ActiveMovie {
            commands,
            decoders,
            finished,
            last_time,
            looped,
            thread: Some(worker),
            stop: None,
        };
        Ok((PlaybackState { handle, resource: request.resource, looped, paused: false }, playback, started_receiver))
    }
}

impl Drop for MpegMovieHost {
    fn drop(&mut self) {
        let _ = self.unload();
    }
}

impl MovieProbe {
    fn prepare(&self, request: MovieRequest) -> RuntimeResult<PreparedMovie> {
        #[cfg(target_os = "android")]
        let trace = Arc::new(crate::movie_android::MovieTrace::begin());
        #[cfg(target_os = "android")]
        trace.event("request", format_args!("resource={:?}", request.resource));
        if !self.enabled {
            #[cfg(target_os = "android")]
            trace.event("disabled", format_args!("reason=playback_setting"));
            return Ok(PreparedMovie::Disabled);
        }
        #[cfg(not(target_os = "android"))]
        let reader = match (self.resolve)(&request.resource) {
            Ok(reader) => reader,
            Err(RuntimeError::ResourceNotFound(_)) => return Ok(PreparedMovie::Missing),
            Err(cause) => return Err(cause),
        };
        #[cfg(not(target_os = "android"))]
        let input = MediaInput::from_reader(reader)?;
        #[cfg(not(target_os = "android"))]
        let format = MovieFormat::detect(&input.prefix()?)?;
        #[cfg(not(target_os = "android"))]
        let (metadata, has_audio) = probe_metadata(input.clone(), format, &self.ffmpeg)?;
        #[cfg(target_os = "android")]
        let source = if let Some(resources) = &self.android_resources {
            let candidate = resources.resolve_mode_utf16(
                &request.resource.encode_utf16().collect::<Vec<_>>(), ResourceMode::LooseFirst,
            ).inspect_err(|cause| trace.event("resolve_error", format_args!("{cause:?}")))?;
            let Some(candidate) = candidate else {
                trace.event("missing", format_args!("source=indexed"));
                return Ok(PreparedMovie::Missing);
            };
            let value = candidate.value;
            let source = match &value.location {
                cs2_runtime::ResourceLocation::File { .. } => "loose",
                cs2_runtime::ResourceLocation::Archive { payload_key: Some(_), .. } => "encrypted_archive",
                cs2_runtime::ResourceLocation::Archive { .. } => "archive",
            };
            trace.event("resolved", format_args!("source={source} bytes={}", value.size));
            crate::movie_android::MovieSource::Indexed(resources.clone(), value.clone())
        } else {
            trace.event("resolved", format_args!("source=stream"));
            crate::movie_android::MovieSource::Streaming(self.resolve.clone(), request.resource.clone())
        };
        #[cfg(target_os = "android")]
        let format = match crate::movie_android::signature(&source) {
            Ok(prefix) => MovieFormat::detect(&prefix)
                .inspect_err(|cause| trace.event("signature_error", format_args!("{cause:?}")))?,
            Err(RuntimeError::ResourceNotFound(_)) => {
                trace.event("missing", format_args!("source=open"));
                return Ok(PreparedMovie::Missing);
            }
            Err(cause) => {
                trace.event("open_error", format_args!("{cause:?}"));
                return Err(cause);
            }
        };
        #[cfg(target_os = "android")]
        trace.event("probe_begin", format_args!("container={format:?} demuxer={}", format.demuxer()));
        #[cfg(target_os = "android")]
        let (metadata, has_audio) = crate::movie_android::probe(source.clone(), format)
            .inspect_err(|cause| trace.event("probe_error", format_args!("{cause:?}")))?;
        #[cfg(target_os = "android")]
        trace.event("probe_ready", format_args!("width={:?} height={:?} has_audio={has_audio} duration={:?}",
            metadata.width, metadata.height, metadata.duration_seconds));
        let (Some(width), Some(height)) = (metadata.width, metadata.height) else {
            return Err(error(
                "movie metadata probe has no supported frame dimensions",
            ));
        };
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16_777_216 {
            return Err(error(
                "movie dimensions exceed the 64 MiB decoded frame limit",
            ));
        }
        Ok(PreparedMovie::Ready(LoadedMovie {
            resource: request.resource,
            rate_percent: Arc::new(AtomicU32::new(100)),
            #[cfg(not(target_os = "android"))]
            input,
            #[cfg(target_os = "android")]
            source,
            #[cfg(target_os = "android")]
            trace,
            format,
            metadata,
            width: width.into(),
            height: height.into(),
            has_audio,
        }))
    }
}

impl MpegMovieHost {
    fn probe(&self) -> MovieProbe {
        MovieProbe {
            resolve: Arc::clone(&self.resolve), enabled: self.enabled,
            #[cfg(not(target_os = "android"))]
            ffmpeg: self.ffmpeg.clone(),
            #[cfg(target_os = "android")]
            android_resources: self.android_resources.clone(),
        }
    }

    fn install_probed(&mut self, prepared: PreparedMovie) -> MovieLoadResult {
        match prepared {
            PreparedMovie::Missing => MovieLoadResult::Missing,
            PreparedMovie::Disabled => MovieLoadResult::Disabled,
            PreparedMovie::Ready(movie) => {
                let metadata = movie.metadata.clone();
                self.loaded = Some(movie);
                MovieLoadResult::Ready(metadata)
            }
        }
    }

    pub(super) fn begin_load(&mut self, request: MovieRequest) -> MovieProbeTicket {
        self.loaded = None;
        let (sender, response) = mpsc::sync_channel(1);
        MovieProbeTicket { work: Some(MovieProbeWork { probe: self.probe(), request, sender }), response }
    }

    pub(super) fn poll_load(&mut self, ticket: &mut MovieProbeTicket) -> RuntimeResult<Option<MovieLoadResult>> {
        if let Some(work) = ticket.work.take() {
            ticket.work = crate::resource_workers::submit(crate::resource_workers::Priority::Demand, work, |work| {
                let _ = work.sender.send(work.probe.prepare(work.request));
            }).err();
            return Ok(None);
        }
        match ticket.response.try_recv() {
            Ok(result) => result.map(|prepared| Some(self.install_probed(prepared))),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(error("movie resource probe worker exited without a result")),
        }
    }
}

impl MovieHost for MpegMovieHost {
    fn load(&mut self, request: MovieRequest) -> RuntimeResult<MovieLoadResult> {
        self.loaded = None;
        let prepared = self.probe().prepare(request)?;
        Ok(self.install_probed(prepared))
    }

    fn play(&mut self, request: MovieRequest) -> RuntimeResult<PlaybackState> {
        let count = if request.looped { 0 } else { 1 };
        self.play_count(request, count)
    }

    fn stop(&mut self, handle: u64) -> RuntimeResult<()> {
        self.stop_preserving_frame(handle)
    }

    fn pause(&mut self, handle: u64, paused: bool) -> RuntimeResult<()> {
        self.poll()?;
        self.send_pause(handle, paused)
    }

    fn finished(&mut self, handle: u64) -> RuntimeResult<bool> {
        self.poll()?;
        if let Some(completion) = self.completed.get(&handle) {
            completion.result.as_ref().map_err(error)?;
        }
        Ok(!self.active.contains_key(&handle))
    }

    fn last_frame_time(&mut self, handle: u64) -> RuntimeResult<Option<f64>> {
        self.poll()?;
        self.presentation_time(handle)
    }
}

/// Locate configured/PATH/winget FFmpeg without executing it or guessing a game DLL.
pub fn discover_ffmpeg() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CS2_FFMPEG").map(PathBuf::from) {
        // A bad explicit setting must fail at spawn; do not silently override it.
        return Some(path);
    }
    let filename = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            let candidate = directory.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        let installed = local.join("Programs/CS2MediaTools/ffmpeg/bin/ffmpeg.exe");
        if installed.is_file() {
            return Some(installed);
        }
        let winget = local.join("Microsoft/WinGet");
        let linked = winget.join("Links/ffmpeg.exe");
        if linked.is_file() {
            return Some(linked);
        }
        let mut packages = std::fs::read_dir(winget.join("Packages"))
            .ok()?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("Gyan.FFmpeg_")
            })
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        packages.sort();
        for package in packages.into_iter().rev() {
            let Ok(children) = std::fs::read_dir(package) else {
                continue;
            };
            for child in children.filter_map(Result::ok) {
                let candidate = child.path().join("bin/ffmpeg.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn discover_ffprobe() -> Option<PathBuf> {
    let decoder = discover_ffmpeg().unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let probe = probe_path(&decoder);
    probe.is_file().then_some(probe)
}

struct DecodedStream<T> {
    packets: mpsc::Receiver<RuntimeResult<Option<T>>>,
    cancellation: Cancellation,
    worker: Option<JoinHandle<()>>,
}

impl<T> DecodedStream<T> {
    fn try_recv(&self) -> std::result::Result<RuntimeResult<Option<T>>, mpsc::TryRecvError> {
        let packet = self.packets.try_recv()?;
        self.cancellation.notify_queue_space();
        Ok(packet)
    }
}

// Decoder timing belongs to the internal scheduler. Keep public MovieFrame
// unchanged for both native presenters and external callback consumers.
struct DecodedVideo {
    frame: Arc<MovieFrame>,
    duration: Option<f64>,
}

impl<T> Drop for DecodedStream<T> {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(target_os = "android")]
fn video_stream(
    movie: &LoadedMovie,
    _ffmpeg: &Path,
    group: &DecoderGroup,
) -> RuntimeResult<DecodedStream<DecodedVideo>> {
    let cancellation = Cancellation::in_process().for_current_packet_consumer();
    group.register(cancellation.clone())?;
    let cancel = cancellation.clone();
    let (sender, packets) = mpsc::sync_channel(2);
    let movie = movie.clone();
    let worker = thread::Builder::new()
        .name("cs2-android-video".into())
        .spawn(move || {
            let result = (|| {
                let (mut decoder, _, _) = crate::movie_android::Decoder::open(
                    movie.source.clone(),
                    movie.format.demuxer(),
                    1,
                    cancel.clone(),
                )?;
                let mut count = 0_u64;
                let mut previous = 0.;
                while let Some(frame) = decoder.next()? {
                    match frame {
                        crate::movie_android::Frame::Video {
                            width,
                            height,
                            time,
                            duration,
                            rgba,
                        } => {
                            let time = time.max(0.);
                            if count != 0 && time < previous {
                                return Err(error(
                                    "Android decoded video timestamps went backwards",
                                ));
                            }
                            previous = time;
                            count += 1;
                            if count == 1 {
                                movie.trace.first(1, "first_decoded", format_args!("pts={time:.6} width={width} height={height}"));
                            }
                            if !send_bounded(
                                &sender,
                                Ok(Some(DecodedVideo {
                                    frame: Arc::new(MovieFrame {
                                        width,
                                        height,
                                        presentation_time: time,
                                        rgba,
                                    }),
                                    duration,
                                })),
                                &cancel,
                            ) {
                                return Ok(());
                            }
                        }
                        _ => {
                            return Err(error(
                                "Android video-only decoder returned a non-video event",
                            ));
                        }
                    }
                }
                if count == 0 {
                    return Err(error("Android FFmpeg decoded no video frames"));
                }
                let _ = send_bounded(&sender, Ok(None), &cancel);
                Ok(())
            })();
            if !cancel.cancelled()
                && let Err(cause) = result
            {
                let _ = send_bounded(&sender, Err(cause), &cancel);
            }
        })
        .map_err(|cause| error(format!("start Android video reader: {cause}")))?;
    Ok(DecodedStream {
        packets,
        cancellation,
        worker: Some(worker),
    })
}

#[cfg(target_os = "android")]
fn audio_stream(
    movie: &LoadedMovie,
    _ffmpeg: &Path,
    group: &DecoderGroup,
) -> RuntimeResult<DecodedStream<Vec<i16>>> {
    let cancellation = Cancellation::in_process().for_current_packet_consumer();
    group.register(cancellation.clone())?;
    let cancel = cancellation.clone();
    let (sender, packets) = mpsc::sync_channel(4);
    let movie = movie.clone();
    let worker = thread::Builder::new()
        .name("cs2-android-movie-audio".into())
        .spawn(move || {
            let result = (|| {
                let (mut decoder, _, _) = crate::movie_android::Decoder::open(
                    movie.source.clone(),
                    movie.format.demuxer(),
                    2,
                    cancel.clone(),
                )?;
                let mut output_frames = 0_u64;
                let mut decoded_frames = 0_u64;
                while let Some(frame) = decoder.next()? {
                    let crate::movie_android::Frame::Audio { time, samples } = frame else {
                        return Err(error(
                            "Android audio-only decoder returned a non-audio event",
                        ));
                    };
                    let target = (time * 48_000.).round();
                    if target <= i64::MIN as f64 || target >= i64::MAX as f64 {
                        return Err(error("Android audio timestamp exceeds its frame clock"));
                    }
                    let target = target as i64;
                    let trim = if target < 0 {
                        target.unsigned_abs()
                    } else {
                        output_frames.saturating_sub(target as u64)
                    }
                    .min((samples.len() / 2) as u64) as usize
                        * 2;
                    let target = target.max(0) as u64;
                    while output_frames < target {
                        let frames = (target - output_frames).min(480);
                        if !send_bounded(&sender, Ok(Some(vec![0; frames as usize * 2])), &cancel) {
                            return Ok(());
                        }
                        output_frames += frames;
                    }
                    decoded_frames += (samples.len() / 2) as u64;
                    for chunk in samples[trim..].chunks(960) {
                        if !send_bounded(&sender, Ok(Some(chunk.to_vec())), &cancel) {
                            return Ok(());
                        }
                        output_frames += (chunk.len() / 2) as u64;
                    }
                }
                if decoded_frames == 0 {
                    return Err(error("Android movie audio track decoded no samples"));
                }
                let _ = send_bounded(&sender, Ok(None), &cancel);
                Ok(())
            })();
            if !cancel.cancelled()
                && let Err(cause) = result
            {
                let _ = send_bounded(&sender, Err(cause), &cancel);
            }
        })
        .map_err(|cause| error(format!("start Android movie audio reader: {cause}")))?;
    Ok(DecodedStream {
        packets,
        cancellation,
        worker: Some(worker),
    })
}

#[cfg(not(target_os = "android"))]
fn video_stream(
    movie: &LoadedMovie,
    ffmpeg: &Path,
    group: &DecoderGroup,
) -> RuntimeResult<DecodedStream<DecodedVideo>> {
    let arguments = [
        "-map".into(),
        "0:v:0".into(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        format!(
            "scale={}:{},format=rgba,showinfo",
            movie.width, movie.height
        ),
        "-fps_mode".into(),
        "passthrough".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgba".into(),
        "pipe:1".into(),
    ];
    let (mut process, mut stdout) = DecoderProcess::spawn(
        ffmpeg,
        movie.input.clone(),
        movie.format.demuxer(),
        &arguments,
        true,
    )?;
    let cancellation = process.cancellation.clone().for_current_packet_consumer();
    group.register(cancellation.clone())?;
    let cancel = cancellation.clone();
    let (sender, packets) = mpsc::sync_channel(2);
    let (width, height) = (movie.width, movie.height);
    let worker = thread::Builder::new()
        .name("cs2-movie-video".into())
        .spawn(move || {
            let result =
                (|| {
                    let frame_length = width as usize * height as usize * 4;
                    let buffer_limit = (64 * 1024 * 1024 / frame_length).clamp(1, 4);
                    let mut frames = 0_u64;
                    let mut previous = 0.0;
                    let mut buffers: Vec<Arc<[u8]>> = Vec::new();
                    loop {
                        let mut rgba = buffers.iter().position(|buffer| Arc::strong_count(buffer) == 1
                            && Arc::weak_count(buffer) == 0).map(|index| buffers.swap_remove(index))
                            .unwrap_or_else(|| std::iter::repeat_n(0, frame_length).collect());
                        let bytes = Arc::get_mut(&mut rgba).ok_or_else(|| error("movie decoder buffer is shared"))?;
                        if !read_packet(&mut stdout, bytes)? {
                            break;
                        }
                        let timing = process.timestamps.recv_timeout(CONTROL_TIMEOUT).map_err(
                            |cause| {
                                error(format!(
                                    "missing decoded frame PTS: {cause}; {}",
                                    process.diagnostic()
                                ))
                            },
                        )??;
                        let time = timing.time;
                        if frames > 0 && time < previous {
                            return Err(error("decoded movie timestamps went backwards"));
                        }
                        previous = time;
                        frames += 1;
                        // The decoder alone may write a buffer. Published frames
                        // retain their own immutable reference until rendering ends.
                        if buffers.len() < buffer_limit {
                            buffers.push(Arc::clone(&rgba));
                        }
                        if !send_bounded(
                            &sender,
                            Ok(Some(DecodedVideo {
                                frame: Arc::new(MovieFrame {
                                    width,
                                    height,
                                    presentation_time: time,
                                    rgba,
                                }),
                                duration: timing.duration,
                            })),
                            &cancel,
                        ) {
                            return Ok(());
                        }
                    }
                    process.finish()?;
                    if frames == 0 {
                        return Err(error("FFmpeg decoded no video frames"));
                    }
                    let _ = send_bounded(&sender, Ok(None), &cancel);
                    Ok(())
                })();
            if !cancel.cancelled()
                && let Err(cause) = result
            {
                let _ = send_bounded(
                    &sender,
                    Err(error(format!("{cause}; {}", process.diagnostic()))),
                    &cancel,
                );
            }
        })
        .map_err(|cause| error(format!("start decoded video reader: {cause}")))?;
    Ok(DecodedStream {
        packets,
        cancellation,
        worker: Some(worker),
    })
}

#[cfg(not(target_os = "android"))]
fn audio_stream(
    movie: &LoadedMovie,
    ffmpeg: &Path,
    group: &DecoderGroup,
) -> RuntimeResult<DecodedStream<Vec<i16>>> {
    let arguments = [
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-af",
        "aresample=48000:async=1:first_pts=0",
        "-ac",
        "2",
        "-ar",
        "48000",
        "-f",
        "s16le",
        "-acodec",
        "pcm_s16le",
        "pipe:1",
    ]
    .map(str::to_owned);
    let (mut process, mut stdout) = DecoderProcess::spawn(
        ffmpeg,
        movie.input.clone(),
        movie.format.demuxer(),
        &arguments,
        false,
    )?;
    let cancellation = process.cancellation.clone().for_current_packet_consumer();
    group.register(cancellation.clone())?;
    let cancel = cancellation.clone();
    let (sender, packets) = mpsc::sync_channel(4);
    let worker = thread::Builder::new()
        .name("cs2-movie-audio".into())
        .spawn(move || {
            let result = (|| {
                let mut total = 0;
                loop {
                    let mut pcm = vec![0_u8; 1920]; // 10 ms, bounded decoder/device queues
                    let mut filled = 0;
                    while filled < pcm.len() {
                        match stdout.read(&mut pcm[filled..]) {
                            Ok(0) => break,
                            Ok(count) => filled += count,
                            Err(cause) if cause.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(cause) => return Err(error(format!("read movie PCM: {cause}"))),
                        }
                    }
                    if filled == 0 {
                        break;
                    }
                    if filled % 4 != 0 {
                        return Err(error("decoded movie PCM ended inside a stereo frame"));
                    }
                    total += filled;
                    let samples = pcm[..filled]
                        .chunks_exact(2)
                        .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
                        .collect();
                    if !send_bounded(&sender, Ok(Some(samples)), &cancel) {
                        return Ok(());
                    }
                }
                process.finish()?;
                if total == 0 {
                    return Err(error("movie audio track decoded no samples"));
                }
                let _ = send_bounded(&sender, Ok(None), &cancel);
                Ok(())
            })();
            if !cancel.cancelled()
                && let Err(cause) = result
            {
                let _ = send_bounded(
                    &sender,
                    Err(error(format!("{cause}; {}", process.diagnostic()))),
                    &cancel,
                );
            }
        })
        .map_err(|cause| error(format!("start decoded audio reader: {cause}")))?;
    Ok(DecodedStream {
        packets,
        cancellation,
        worker: Some(worker),
    })
}

#[cfg(not(target_os = "android"))]
fn probe_metadata(
    input: Arc<MediaInput>,
    format: MovieFormat,
    ffmpeg: &Path,
) -> RuntimeResult<(MovieMetadata, bool)> {
    let ffprobe = probe_path(ffmpeg);
    let (mut process, stdout) = DecoderProcess::probe_streams(&ffprobe, input, format.demuxer())?;
    let _deadline = DecoderDeadline::arm(process.cancellation.clone(), START_TIMEOUT)?;
    let mut text = String::new();
    stdout
        .take(65_537)
        .read_to_string(&mut text)
        .map_err(|cause| error(format!("read movie metadata: {cause}")))?;
    if text.len() > 65_536 {
        return Err(error("movie stream inventory exceeds 64 KiB"));
    }
    process.finish()?;
    parse_metadata(&text)
}

fn probe_path(ffmpeg: &Path) -> PathBuf {
    std::env::var_os("CS2_FFPROBE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let filename = if cfg!(windows) {
                "ffprobe.exe"
            } else {
                "ffprobe"
            };
            if ffmpeg.components().count() > 1 {
                let sibling = ffmpeg.with_file_name(filename);
                if sibling.is_file() {
                    return sibling;
                }
            }
            if let Some(paths) = std::env::var_os("PATH") {
                for directory in std::env::split_paths(&paths) {
                    let candidate = directory.join(filename);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
            PathBuf::from(filename)
        })
}

fn parse_metadata(text: &str) -> RuntimeResult<(MovieMetadata, bool)> {
    let mut metadata = MovieMetadata::default();
    let mut fields = HashMap::new();
    let mut section = "";
    let mut has_audio = false;
    let mut video_found = false;
    let mut container_duration = None;
    for line in text.lines().map(str::trim) {
        match line {
            "[STREAM]" => {
                fields.clear();
                section = "stream";
            }
            "[/STREAM]" => {
                match fields.get("codec_type").copied() {
                    Some("audio") => has_audio = true,
                    Some("video") if !video_found => {
                        video_found = true;
                        let width = fields.get("width").and_then(|value| value.parse().ok());
                        let height = fields.get("height").and_then(|value| value.parse().ok());
                        if let (Some(width), Some(height)) = (width, height) {
                            let size = movie_display_size(
                                width,
                                height,
                                fields.get("sample_aspect_ratio").copied(),
                                fields.get("rotation").copied(),
                            )?;
                            metadata.width = Some(size.0);
                            metadata.height = Some(size.1);
                        }
                        metadata.time_base = fields
                            .get("avg_frame_rate")
                            .and_then(|value| parse_rate(value))
                            .or_else(|| {
                                fields
                                    .get("r_frame_rate")
                                    .and_then(|value| parse_rate(value))
                            });
                        // Native998 asks for video duration. A longer audio
                        // stream must not replace a valid video-stream value.
                        metadata.duration_seconds = fields
                            .get("duration")
                            .and_then(|value| parse_seconds(value))
                            .or_else(|| {
                                let ticks = fields.get("duration_ts")?.parse::<u64>().ok()?;
                                let (numerator, denominator) =
                                    fields.get("time_base")?.split_once('/')?;
                                let numerator = numerator.parse::<u64>().ok()?;
                                let denominator = denominator.parse::<u64>().ok()?;
                                (denominator != 0)
                                    .then_some(ticks as f64 * numerator as f64 / denominator as f64)
                            })
                            .or_else(|| {
                                fields
                                    .get("TAG:DURATION")
                                    .and_then(|value| parse_clock_duration(value))
                            })
                            .or_else(|| {
                                let frames = fields.get("nb_frames")?.parse::<u64>().ok()?;
                                let base = metadata.time_base?;
                                Some(
                                    frames as f64 * f64::from(base.numerator)
                                        / f64::from(base.denominator),
                                )
                            })
                            .filter(|seconds| seconds.is_finite() && *seconds >= 0.);
                    }
                    _ => {}
                }
                section = "";
            }
            "[FORMAT]" => section = "format",
            "[/FORMAT]" => section = "",
            "[SIDE_DATA]" => {}
            "[/SIDE_DATA]" => {}
            _ => {
                if let Some((key, value)) = line.split_once('=') {
                    if section == "stream" {
                        fields.insert(key, value);
                    }
                    if section == "format" && key == "duration" {
                        container_duration = parse_seconds(value);
                    }
                }
            }
        }
    }
    if !video_found {
        return Err(error("ffprobe found no video stream"));
    }
    // Formats without a per-stream duration can only supply a container
    // estimate. Keep it as fallback, never override a video-specific value.
    metadata.duration_seconds = metadata.duration_seconds.or(container_duration);
    Ok((metadata, has_audio))
}

fn parse_seconds(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.)
}

fn movie_display_size(
    width: u32,
    height: u32,
    aspect: Option<&str>,
    rotation: Option<&str>,
) -> RuntimeResult<(u16, u16)> {
    let ratio = aspect
        .and_then(|text| text.split_once(':'))
        .and_then(|(numerator, denominator)| {
            let numerator = numerator.parse::<u32>().ok()?;
            let denominator = denominator.parse::<u32>().ok()?;
            (numerator != 0 && denominator != 0)
                .then_some(f64::from(numerator) / f64::from(denominator))
        })
        .unwrap_or(1.);
    let rotation = rotation
        .map(|text| {
            text.parse::<f64>()
                .map_err(|_| error("movie display rotation is not numeric"))
        })
        .transpose()?
        .unwrap_or(0.);
    if !rotation.is_finite() {
        return Err(error("movie display rotation is not finite"));
    }
    // FFmpeg's input autorotation supplies the pixels; output scale must use
    // the corresponding display boundary, not squeeze it back to encoded SAR.
    let radians = rotation.to_radians();
    let display_width = f64::from(width) * ratio;
    let display_height = f64::from(height);
    let output_width =
        (display_width * radians.cos().abs() + display_height * radians.sin().abs() - 1e-9).ceil();
    let output_height =
        (display_width * radians.sin().abs() + display_height * radians.cos().abs() - 1e-9).ceil();
    if !output_width.is_finite()
        || !output_height.is_finite()
        || output_width < 1.
        || output_height < 1.
        || output_width > f64::from(u16::MAX)
        || output_height > f64::from(u16::MAX)
        || output_width * output_height > 16_777_216.
    {
        return Err(error(
            "movie display dimensions exceed the decoded frame limit",
        ));
    }
    Ok((output_width as u16, output_height as u16))
}

fn parse_clock_duration(value: &str) -> Option<f64> {
    let mut parts = value.split(':');
    let hours = parts.next()?.parse::<u64>().ok()?;
    let minutes = parts.next()?.parse::<u64>().ok()?;
    let seconds = parse_seconds(parts.next()?)?;
    if parts.next().is_some() || minutes >= 60 || seconds >= 60. {
        return None;
    }
    Some(hours as f64 * 3600. + minutes as f64 * 60. + seconds)
}

fn parse_rate(value: &str) -> Option<MovieTimeBase> {
    let (frames, seconds) = value.split_once('/')?;
    let frames = frames.parse::<u32>().ok()?;
    let seconds = seconds.parse::<u32>().ok()?;
    if frames == 0 || seconds == 0 {
        return None;
    }
    Some(MovieTimeBase {
        numerator: seconds,
        denominator: frames,
    })
}

fn read_packet(reader: &mut impl Read, packet: &mut [u8]) -> RuntimeResult<bool> {
    let mut offset = 0;
    while offset < packet.len() {
        match reader.read(&mut packet[offset..]) {
            Ok(0) if offset == 0 => return Ok(false),
            Ok(0) => return Err(error("FFmpeg ended inside a decoded video frame")),
            Ok(count) => offset += count,
            Err(cause) if cause.kind() == std::io::ErrorKind::Interrupted => {}
            Err(cause) => return Err(error(format!("read decoded movie frame: {cause}"))),
        }
    }
    Ok(true)
}

struct WallClock {
    origin: Instant,
    media_origin: f64,
    rate_percent: u32,
    paused: bool,
}

impl WallClock {
    fn new(media_origin: f64, rate_percent: u32) -> Self {
        Self {
            origin: Instant::now(),
            media_origin,
            rate_percent,
            paused: false,
        }
    }

    fn seconds(&self) -> f64 {
        if self.paused {
            self.media_origin
        } else {
            self.media_origin
                + self.origin.elapsed().as_secs_f64() * f64::from(self.rate_percent) / 100.
        }
    }

    fn pause(&mut self, paused: bool) {
        self.configure(paused, self.rate_percent);
    }

    fn configure(&mut self, paused: bool, rate_percent: u32) {
        if self.paused != paused || self.rate_percent != rate_percent {
            self.media_origin = self.seconds();
            self.origin = Instant::now();
            self.paused = paused;
            self.rate_percent = rate_percent;
        }
    }
}

struct AudioRateSection {
    output_frame: u64,
    source_phase: u64,
    rate_percent: u32,
}

#[derive(Default)]
struct MoviePcm {
    // Position of the next output sample, in hundredths of an input frame.
    // A negative phase interpolates between the previous packet and this one.
    phase: i64,
    previous: [i16; 2],
    pending: Vec<i16>,
    pending_rate: u32,
    adjusted: Vec<i16>,
    output_frames: u64,
    source_phase: u64,
    rate_sections: VecDeque<AudioRateSection>,
}

impl MoviePcm {
    fn submit(
        &mut self,
        samples: &[i16],
        rate_percent: u32,
        gain: i32,
        mut accept: impl FnMut(&[i16]) -> RuntimeResult<bool>,
    ) -> RuntimeResult<bool> {
        if self.pending_rate != rate_percent && !self.flush(gain, &mut accept)? {
            return Ok(false);
        }
        self.pending_rate = rate_percent;
        let packet_end = (samples.len() / 2) as i64 * 100;
        // An empty packet marks EOF. Repeat the last pair for any remaining
        // fractional source positions before the end of the audio track.
        let last_phase = if samples.is_empty() { -1 } else { packet_end - 100 };
        while self.phase <= last_phase && self.pending.len() < MOVIE_PCM_FRAMES * 2 {
            let frame = self.phase.div_euclid(100);
            let fraction = self.phase.rem_euclid(100) as i32;
            for channel in 0..2 {
                let left = if frame < 0 {
                    self.previous[channel]
                } else {
                    samples[frame as usize * 2 + channel]
                };
                let right = if fraction == 0 || samples.is_empty() {
                    left
                } else {
                    samples[(frame + 1) as usize * 2 + channel]
                };
                let interpolated = i32::from(left) * (100 - fraction) + i32::from(right) * fraction;
                self.pending.push((interpolated / 100) as i16);
            }
            self.phase += i64::from(rate_percent);
        }
        let packet_consumed = self.phase > last_phase;
        if packet_consumed && !samples.is_empty() {
            self.phase -= packet_end;
            self.previous.copy_from_slice(&samples[samples.len() - 2..]);
        }
        if self.pending.len() == MOVIE_PCM_FRAMES * 2 || samples.is_empty() {
            let flushed = self.flush(gain, &mut accept)?;
            return Ok(packet_consumed && (flushed || !samples.is_empty()));
        }
        Ok(packet_consumed)
    }

    fn flush(
        &mut self,
        gain: i32,
        accept: impl FnOnce(&[i16]) -> RuntimeResult<bool>,
    ) -> RuntimeResult<bool> {
        if self.pending.is_empty() {
            return Ok(true);
        }
        self.adjusted.clear();
        self.adjusted.extend(
            self.pending.iter().map(|sample| (i32::from(*sample) * gain / 100) as i16),
        );
        if !accept(&self.adjusted)? {
            return Ok(false);
        }
        self.record_output((self.pending.len() / 2) as u64, self.pending_rate);
        self.pending.clear();
        Ok(true)
    }

    fn record_output(&mut self, frames: u64, rate_percent: u32) {
        if self
            .rate_sections
            .back()
            .is_none_or(|last| last.rate_percent != rate_percent)
        {
            self.rate_sections.push_back(AudioRateSection {
                output_frame: self.output_frames,
                source_phase: self.source_phase,
                rate_percent,
            });
        }
        self.output_frames += frames;
        self.source_phase += frames * u64::from(rate_percent);
    }

    fn position_seconds(&mut self, device_seconds: f64) -> f64 {
        let consumed = (device_seconds * 48_000.).min(self.output_frames as f64);
        // A rate change applies to new output. Keep previous sections until
        // the device has consumed their samples, even if playback is paused.
        while self
            .rate_sections
            .get(1)
            .is_some_and(|next| next.output_frame as f64 <= consumed)
        {
            self.rate_sections.pop_front();
        }
        self.rate_sections.front().map_or(0., |section| {
            let source_phase = section.source_phase as f64
                + (consumed - section.output_frame as f64) * f64::from(section.rate_percent);
            source_phase / 4_800_000.
        })
    }
}

#[cfg(test)]
mod movie_rate_tests {
    use super::*;

    #[test]
    fn queued_pcm_keeps_its_rate_across_backpressure_and_speed_changes() {
        let mut pcm = MoviePcm::default();
        let constant = vec![200; MOVIE_PCM_FRAMES * 2];
        assert!(pcm.submit(&constant, 100, 100, |_| Ok(false)).unwrap());
        assert_eq!(pcm.output_frames, 0);
        assert!(!pcm.submit(&constant, 200, 100, |_| Ok(false)).unwrap());

        let mut output = Vec::new();
        let mut accept = |samples: &[i16]| {
            output.push(samples.len() / 2);
            assert!(samples.iter().all(|sample| *sample == 100));
            Ok(true)
        };
        assert!(pcm.submit(&constant, 200, 50, &mut accept).unwrap());
        assert!(pcm.submit(&constant, 200, 50, &mut accept).unwrap());
        assert_eq!(output, [MOVIE_PCM_FRAMES, MOVIE_PCM_FRAMES]);
        assert!((pcm.position_seconds(0.005) - 0.005).abs() < 1e-9);
        assert!((pcm.position_seconds(0.010) - 0.010).abs() < 1e-9);
        assert!((pcm.position_seconds(0.015) - 0.020).abs() < 1e-9);
        assert!((pcm.position_seconds(0.020) - 0.030).abs() < 1e-9);
    }

    #[test]
    fn half_speed_interpolates_between_packets_and_finishes_at_the_source_duration() {
        let mut pcm = MoviePcm::default();
        let mut output = Vec::<i16>::new();
        let mut accept = |samples: &[i16]| {
            output.extend_from_slice(samples);
            Ok(true)
        };
        for packet in [[0, 40, 100, 140], [200, 240, 300, 340]] {
            assert!(pcm.submit(&packet, 50, 100, &mut accept).unwrap());
        }
        assert!(pcm.submit(&[], 50, 100, &mut accept).unwrap());
        assert_eq!(
            output,
            [0, 40, 50, 90, 100, 140, 150, 190, 200, 240, 250, 290, 300, 340, 300, 340],
        );
        assert!((pcm.position_seconds(8. / 48_000.) - 4. / 48_000.).abs() < 1e-9);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_iteration(
    handle: u64,
    movie: &LoadedMovie,
    ffmpeg: &Path,
    muted: bool,
    audio_factory: &Arc<dyn MovieAudioFactory>,
    volume: &AtomicU32,
    host_paused: &AtomicBool,
    commands: &mpsc::Receiver<MovieCommand>,
    group: &DecoderGroup,
    surface: &MovieFrameSurface,
    presenter: Option<&dyn MovieFramePresenter>,
    last_time: &AtomicU64,
    started: &mut Option<mpsc::SyncSender<RuntimeResult<()>>>,
) -> RuntimeResult<bool> {
    let video = video_stream(movie, ffmpeg, group)?;
    let audio_stream = if movie.has_audio && !muted {
        Some(audio_stream(movie, ffmpeg, group)?)
    } else {
        None
    };
    let mut audio = if audio_stream.is_some() {
        Some(audio_factory.open()?)
    } else {
        None
    };
    if let Some(output) = audio.as_mut() {
        output.pause(true)?;
    }
    let mut rate_percent = movie.rate_percent.load(Ordering::Acquire);
    let mut clock = WallClock::new(0., rate_percent);
    clock.pause(true);
    let mut running = false;
    let mut paused = false;
    let mut next_video = None;
    let mut pending_pcm = None;
    let mut pcm = MoviePcm::default();
    let mut video_eof = false;
    let mut audio_eof = audio.is_none();
    let mut audio_tail: Option<WallClock> = None;
    let mut last_video_time = None;
    let nominal_frame = movie
        .metadata
        .time_base
        .filter(|base| base.numerator != 0 && base.denominator != 0)
        .map(
            |MovieTimeBase {
                 numerator,
                 denominator,
             }| f64::from(numerator) / f64::from(denominator),
        )
        .unwrap_or(1.0 / 30.0);
    let mut last_interval = nominal_frame;
    loop {
        if group.cancelled.load(Ordering::Acquire) {
            if let Some(output) = audio.as_mut() {
                output.stop()?;
            }
            return Ok(false);
        }
        // Process control before inspecting potentially full decoder queues.
        loop {
            let command = match commands.try_recv() {
                Ok(command) => command,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(output) = audio.as_mut() { output.stop()?; }
                    return Ok(false);
                }
            };
            match command {
                MovieCommand::Stop => {
                    if let Some(output) = audio.as_mut() {
                        output.stop()?;
                    }
                    return Ok(false);
                }
                MovieCommand::Pause(value, acknowledge) => {
                    let suspended = host_paused.load(Ordering::Acquire);
                    if let Some(tail) = audio_tail.as_mut() {
                        tail.pause(value || suspended);
                    }
                    let result = if let Some(output) = audio.as_mut() {
                        output.pause(value || suspended || !running)
                    } else {
                        Ok(())
                    };
                    let _ = acknowledge.send(result.as_ref().map(|_| ()).map_err(error));
                    result?;
                    paused = value;
                    clock.pause(value || suspended || !running);
                }
                MovieCommand::HostPause(acknowledge) => {
                    let suspended = host_paused.load(Ordering::Acquire);
                    if let Some(tail) = audio_tail.as_mut() {
                        tail.pause(paused || suspended);
                    }
                    let result = if let Some(output) = audio.as_mut() {
                        output.pause(paused || suspended || !running)
                    } else {
                        Ok(())
                    };
                    clock.pause(paused || suspended || !running);
                    let _ = acknowledge.send(result.as_ref().map(|_| ()).map_err(error));
                    result?;
                }
            }
        }
        if next_video.is_none() && !video_eof {
            match video.try_recv() {
                Ok(frame) => match frame? {
                    Some(frame) => next_video = Some(frame),
                    None => video_eof = true,
                },
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(error("video reader exited without a validated EOF"));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if pending_pcm.is_none()
            && !audio_eof
            && let Some(stream) = audio_stream.as_ref()
        {
            match stream.try_recv() {
                Ok(samples) => match samples? {
                    Some(samples) => pending_pcm = Some(samples),
                    None => {
                        audio_eof = true;
                        pending_pcm = Some(Vec::new());
                    }
                },
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(error("audio reader exited without a validated EOF"));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let suspended = host_paused.load(Ordering::Acquire);
        rate_percent = movie.rate_percent.load(Ordering::Acquire);
        clock.configure(paused || suspended || !running, rate_percent);
        if !running
            && suspended
            && started.is_some()
            && let Some(frame) = next_video.as_ref()
        {
            surface.present(handle, frame.frame.clone())?;
            if let Some(started) = started.take() {
                let _ = started.send(Ok(()));
            }
        }
        let submitted_before = pcm.output_frames;
        let consumed_packet = if !paused
            && !suspended
            && let (Some(output), Some(samples)) = (audio.as_mut(), pending_pcm.as_ref())
        {
            pcm.submit(
                samples,
                rate_percent,
                volume.load(Ordering::Acquire).min(100) as i32,
                |samples| output.submit(samples),
            )?
        } else {
            false
        };
        if consumed_packet {
            pending_pcm = None;
        }
        let audio_primed = pcm.output_frames >= MOVIE_PCM_FRAMES as u64
            || audio_eof && pending_pcm.is_none();
        if !running && next_video.is_some() && (audio.is_none() || audio_primed) {
            running = true;
            clock = WallClock::new(0., rate_percent);
            clock.pause(paused || suspended);
            if let Some(output) = audio.as_mut() {
                output.pause(paused || suspended)?;
            }
        }
        let mut now = if let Some(output) = audio.as_mut() {
            pcm.position_seconds(output.position_seconds()?)
        } else {
            clock.seconds()
        };
        // When a shorter audio track drains, continue video on a wall clock
        // anchored to the last real device position.
        if running
            && audio_eof
            && pending_pcm.is_none()
            && let Some(output) = audio.as_mut()
            && output.drained()?
        {
            let tail = audio_tail.get_or_insert_with(|| WallClock::new(now, rate_percent));
            tail.configure(paused || suspended, rate_percent);
            now = tail.seconds();
        }
        if running
            && !paused
            && !suspended
            && next_video
                .as_ref()
                .is_some_and(|video| video.frame.presentation_time <= now + 0.001)
        {
            let video = next_video.take().expect("checked above");
            let frame = video.frame;
            if let Some(previous) = last_video_time
                && frame.presentation_time > previous
            {
                last_interval = frame.presentation_time - previous;
            }
            if let Some(duration) = video.duration {
                last_interval = duration;
            }
            last_video_time = Some(frame.presentation_time);
            surface.present(handle, frame.clone())?;
            if let Some(presenter) = presenter {
                presenter.present(handle, frame.clone())?;
                last_time.store(frame.presentation_time.to_bits(), Ordering::Release);
            }
            if let Some(started) = started.take() {
                let _ = started.send(Ok(()));
            }
        }
        if video_eof
            && next_video.is_none()
            && audio_eof
            && pending_pcm.is_none()
            && !paused
            && !suspended
        {
            let drained = match audio.as_mut() {
                Some(output) => output.drained()?,
                None => true,
            };
            if drained && last_video_time.is_some_and(|time| now >= time + last_interval) {
                if let Some(output) = audio.as_mut() {
                    output.stop()?;
                }
                return Ok(true);
            }
        }
        if !consumed_packet && pcm.output_frames == submitted_before {
            let until_video = next_video.as_ref().map_or(0.020, |video| {
                (video.frame.presentation_time - now - 0.001) * 100. / f64::from(rate_percent.max(1))
            });
            if paused || suspended {
                // Packet arrival and control delivery both preserve an unpark
                // token even if they race with the transition into this wait.
                thread::park();
                continue;
            }
            let seconds = if audio.is_some() && (!audio_eof || pending_pcm.is_some()) {
                until_video.clamp(0.001, 0.005)
            } else if video_eof && let Some(last) = last_video_time {
                (last + last_interval - now).clamp(0.001, 0.020)
            } else {
                until_video.clamp(0.001, 0.020)
            };
            thread::park_timeout(Duration::from_secs_f64(seconds));
        }
    }
}
