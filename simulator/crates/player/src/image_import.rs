//! Ordinary 1007/1008 address a kind-60 task. Command 578 reports thread
//! completion, including cancellation and failure, independently of CopyFile's
//! success flag. A worker can only stage bytes. The live owner publishes them.
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc, atomic::{AtomicU64, Ordering}};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use cs2_runtime::{ResourceCandidate, ResourceLocation, ResourceStamp, TaskCommand};
use cs2_script::{NativeReturn, ScriptError};

use super::{HeadlessPlayer, LoggingHost, LogicEvent, image_export_native::private_path,
    native_state_error, read_u32, resource_workers};

#[derive(Debug, Clone)]
pub enum HostImageImportRequest {
    Select { id: u64, initial_directory: Option<PathBuf> },
    ConfirmOverwrite { id: u64, destination: PathBuf },
}

pub(super) struct Import {
    id: u64,
    started: Instant,
    delivered: bool,
    phase: Phase,
}

enum Phase {
    Select(String),
    Confirm(Transfer),
    Copying { _owner: Arc<()>, done: mpsc::Receiver<Result<Staged>> },
    Finished,
}

enum Input {
    Path(PathBuf),
    // A document provider owns the original. Only this duplicate descriptor
    // crosses to the worker. There is no local parent directory to remember.
    Document { file: File, name: String },
}

struct Transfer {
    source: Input,
    destination: PathBuf,
    previous: Option<ResourceStamp>,
}

struct Staged {
    temporary: PathBuf,
    destination: PathBuf,
    previous: Option<ResourceStamp>,
    remember: Option<PathBuf>,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}

fn destination_version(path: &Path) -> Result<Option<ResourceStamp>> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure!(metadata.is_file(), "image library destination must be a regular file");
    let file = ResourceCandidate { name: String::new(), size: metadata.len(), priority: 0,
        location: ResourceLocation::File { path: path.to_owned() } };
    Ok(Some(ResourceStamp::observe_metadata(&file, &metadata).context("image library file identity")?))
}

impl Transfer {
    fn new(root: &Path, library: &str, source: Input) -> Result<Self> {
        let name = match &source {
            Input::Path(path) => {
                ensure!(path.is_absolute(), "image selection requires an absolute path");
                path.file_name().and_then(|name| name.to_str()).context("invalid image name")?
            }
            Input::Document { name, .. } => name.as_str(),
        };
        ensure!(!name.contains(['/', '\\', ':', '\0']) && Path::new(name).extension().is_some_and(|ext|
            ["bmp", "png", "jpg"].into_iter().any(|allowed| ext.eq_ignore_ascii_case(allowed))),
            "expected a BMP, PNG or JPG file");
        let destination = private_path(root, &format!("{library}/{name}"))?;
        let previous = destination_version(&destination)?;
        Ok(Self { source, destination, previous })
    }

    fn submit(self, id: u64, root: &Path) -> Result<Phase> {
        let owner = Arc::new(());
        let (sender, done) = mpsc::channel();
        let job = CopyJob { id, root: root.to_owned(), transfer: self, owner: Arc::downgrade(&owner), sender };
        if resource_workers::submit(resource_workers::Priority::Demand, job, CopyJob::run).is_err() {
            bail!("image import worker unavailable");
        }
        Ok(Phase::Copying { _owner: owner, done })
    }
}

struct CopyJob {
    id: u64,
    root: PathBuf,
    transfer: Transfer,
    owner: Weak<()>,
    sender: mpsc::Sender<Result<Staged>>,
}

impl CopyJob {
    fn run(self) {
        if self.owner.strong_count() == 0 { return; }
        let result = Staged::copy(self.transfer, &self.root, self.id, &self.owner);
        let _ = self.sender.send(result);
    }
}

// A document provider may return a pipe whose producer stalls or disappears.
// Wait for readable data in short cancellable intervals on the copy worker.
#[cfg(unix)]
fn wait_for_pipe(input: &File, owner: &Weak<()>) -> Result<()> {
    use std::os::fd::AsRawFd;
    let started = Instant::now();
    let mut descriptor = libc::pollfd { fd: input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    loop {
        ensure!(owner.strong_count() != 0, "image import cancelled");
        ensure!(started.elapsed() < Duration::from_secs(15), "document provider stopped sending image data");
        // The borrowed File owns this descriptor for the entire poll.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if ready > 0 {
            ensure!(descriptor.revents & (libc::POLLERR | libc::POLLNVAL) == 0, "document pipe failed");
            return Ok(());
        }
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted { return Err(error.into()); }
        }
    }
}

impl Staged {
    fn copy(transfer: Transfer, root: &Path, id: u64, owner: &Weak<()>) -> Result<Self> {
        let (mut input, remember) = match transfer.source {
            Input::Path(path) => {
                ensure!(fs::metadata(&path)?.is_file(), "selected image is not a file");
                if transfer.previous.is_some() {
                    ensure!(path.canonicalize()? != transfer.destination.canonicalize()?,
                        "selected file already belongs to this image library");
                }
                (File::open(&path)?, path.parent().map(Path::to_owned))
            }
            Input::Document { file, .. } => (file, None),
        };
        #[cfg(unix)]
        let pipe = {
            use std::os::unix::fs::FileTypeExt;
            let kind = input.metadata()?.file_type();
            ensure!(kind.is_file() || kind.is_fifo(), "unsupported image document descriptor");
            kind.is_fifo()
        };
        let directory = transfer.destination.parent().context("image library has no directory")?;
        fs::create_dir_all(directory)?;
        ensure!(directory.canonicalize()?.starts_with(root.canonicalize()?), "image library escaped save root");
        let temporary = directory.join(format!(".cs2-import-{}-{id}.tmp", std::process::id()));
        let mut output = OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        let staged = Self { temporary, destination: transfer.destination, previous: transfer.previous, remember };
        let mut block = [0; 64 * 1024];
        loop {
            ensure!(owner.strong_count() != 0, "image import cancelled");
            #[cfg(unix)]
            if pipe { wait_for_pipe(&input, owner)?; }
            let count = input.read(&mut block)?;
            if count == 0 { break; }
            output.write_all(&block[..count])?;
        }
        output.sync_all()?;
        Ok(staged)
    }

    fn publish(mut self, root: &Path) -> Result<Option<PathBuf>> {
        let target = &self.destination;
        let parent = target.parent().context("missing image library directory")?;
        ensure!(parent.canonicalize()?.starts_with(root.canonicalize()?), "image library moved outside save root");
        if self.previous.is_some() {
            ensure!(destination_version(target)? == self.previous, "overwrite target changed");
            fs::rename(&self.temporary, target)?;
        } else {
            // Do not overwrite a new file that appeared after selection.
            #[cfg(any(windows, target_os = "android"))]
            move_new(&self.temporary, target)?;
            #[cfg(not(any(windows, target_os = "android")))]
            fs::hard_link(&self.temporary, target)?;
        }
        Ok(self.remember.take())
    }
}

#[cfg(target_os = "android")]
fn move_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    // Android shared storage can reject hard links even in a writable game
    // folder. The libc renameat2 wrapper requires API 30, but we support 26.
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(destination.as_os_str().as_bytes())?;
    // Both C strings live through the syscall. Never replace a late arrival.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD, from.as_ptr(),
            libc::AT_FDCWD, to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => fs::hard_link(source, destination),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn move_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(existing: *const u16, new: *const u16) -> i32;
    }
    let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let from = wide(source);
    let to = wide(destination);
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl Import {
    fn finish(&mut self, events: &mut Vec<LogicEvent>, frame: u64, result: Result<&str>) {
        self.phase = Phase::Finished;
        self.delivered = false;
        let outcome = match result {
            Ok(value) => value.to_owned(),
            Err(error) => format!("failed error={error:#}"),
        };
        events.push(LogicEvent { frame, kind: "image-import".into(),
            detail: format!("request={} outcome={outcome}", self.id) });
    }
}

impl super::native_tasks::NativeTaskStore {
    fn live_image_import(&self, target: u32) -> bool {
        self.task_is_registered(target) && matches!(self.message_task_state(target), Some((60, 0, _)))
    }
}

impl LoggingHost<'_> {
    pub(super) fn image_import_native(&mut self, index: u32, args: &[u8]) -> cs2_script::Result<NativeReturn> {
        if !self.data_services.capability_resolver().has_image_import() {
            return Err(ScriptError::UnimplementedNativeCall { index });
        }
        if args.len() != 4 { return Err(native_state_error("image import requires one task ID")); }
        let target = read_u32(args, 0)?;
        if !self.task_is_reachable(target) || !self.data_services.tasks.live_image_import(target) {
            return Err(native_state_error("image import requires a live kind-60 task"));
        }
        let mut output = 0;
        let command = TaskCommand { target: target as i32, sender: self.execution.current_task_id as i32,
            code: if index == 1007 { 577 } else { 578 }, data: [0; 3] };
        self.receive_task_command(command, &mut Default::default(), &mut output, 0)?
            .ok_or_else(|| native_state_error("image import receiver unavailable"))?;
        Ok(if index == 1007 { NativeReturn::Continue } else { NativeReturn::Value(output) })
    }

    pub(super) fn start_image_import(&mut self, target: u32) -> cs2_script::Result<()> {
        // The native worker pointer is retained through destruction, including
        // after completion. Sending 577 twice must never open a second picker.
        if self.data_services.tasks.image_imports.contains_key(&target) { return Ok(()); }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| native_state_error("image import request IDs exhausted"))?;
        let mut import = Import { id, started: Instant::now(), delivered: false, phase: Phase::Finished };
        let library = if self.data_services.image_import_enabled { self.image_import_library() }
            else { Err(anyhow::anyhow!("no image selection host")) };
        match library {
            Ok(path) => import.phase = Phase::Select(path),
            Err(error) => import.finish(self.observation.events, self.observation.frame, Err(error)),
        }
        self.data_services.tasks.image_imports.insert(target, import);
        Ok(())
    }

    pub(super) fn poll_image_import(&mut self, target: u32) -> bool {
        if !self.data_services.tasks.live_image_import(target) {
            self.data_services.tasks.image_imports.remove(&target);
            return true;
        }
        let Some(import) = self.data_services.tasks.image_imports.get_mut(&target) else { return true; };
        let result = match &import.phase {
            Phase::Finished => return true,
            _ if import.started.elapsed() >= Duration::from_secs(300) => Err(anyhow::anyhow!("image import timed out")),
            Phase::Select(_) | Phase::Confirm(_) => return false,
            Phase::Copying { done, .. } => match done.try_recv() {
                Ok(result) => result.and_then(|staged| staged.publish(self.storage.save_root)),
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("image import worker exited")),
            },
        };
        let outcome = result.map(|directory| {
            if directory.is_some() { self.data_services.configuration.image_import_directory = directory; }
            "copied"
        });
        import.finish(self.observation.events, self.observation.frame, outcome);
        true
    }
}

impl HeadlessPlayer {
    pub fn enable_host_image_import(&mut self) { self.data_services.image_import_enabled = true; }

    pub fn take_host_image_import_request(&mut self) -> Option<HostImageImportRequest> {
        let tasks = &self.data_services.tasks;
        // Only a live outstanding UI receipt occupies the session's picker.
        // Copy workers do not hold it, even while a previous transfer runs.
        if tasks.image_imports.iter().any(|(&target, import)| import.delivered && tasks.live_image_import(target)) {
            return None;
        }
        let target = tasks.image_imports.iter().find_map(|(&target, import)| {
            (matches!(import.phase, Phase::Select(_) | Phase::Confirm(_))
                && tasks.live_image_import(target)).then_some(target)
        })?;
        let import = self.data_services.tasks.image_imports.get_mut(&target)?;
        import.delivered = true;
        let id = import.id;
        match &import.phase {
            Phase::Select(_) => Some(HostImageImportRequest::Select {
                id, initial_directory: self.data_services.configuration.image_import_directory.clone(),
            }),
            Phase::Confirm(transfer) => Some(HostImageImportRequest::ConfirmOverwrite {
                id, destination: transfer.destination.clone(),
            }),
            _ => None,
        }
    }

    /// A false receipt belongs to a retired task, another stage or an already
    /// consumed request. The host may discard it without altering current work.
    pub fn complete_host_image_import_selection(&mut self, id: u64, result: Result<Option<PathBuf>, String>) -> bool {
        self.accept_image_import(id, result.map(|path| path.map(Input::Path)))
    }

    /// The caller transfers an owned read-only descriptor. Stale replies,
    /// declined overwrites and cancelled tasks release it without a copy.
    pub fn complete_host_image_import_document(&mut self, id: u64, name: String, file: File) -> bool {
        self.accept_image_import(id, Ok(Some(Input::Document { name, file })))
    }

    fn accept_image_import(&mut self, id: u64, result: Result<Option<Input>, String>) -> bool {
        self.complete_image_import(id, false, |phase, root| {
            let Phase::Select(library) = phase else { bail!("expected image selection"); };
            let Some(source) = result.map_err(anyhow::Error::msg)? else { return Ok(None); };
            let transfer = Transfer::new(root, &library, source)?;
            if transfer.previous.is_some() { return Ok(Some(Phase::Confirm(transfer))); }
            transfer.submit(id, root).map(Some)
        })
    }

    pub fn complete_host_image_import_overwrite(&mut self, id: u64, result: Result<bool, String>) -> bool {
        self.complete_image_import(id, true, |phase, root| {
            let Phase::Confirm(transfer) = phase else { bail!("expected overwrite confirmation"); };
            if !result.map_err(anyhow::Error::msg)? { return Ok(None); }
            transfer.submit(id, root).map(Some)
        })
    }

    fn complete_image_import(&mut self, id: u64, overwrite: bool,
        complete: impl FnOnce(Phase, &Path) -> Result<Option<Phase>>) -> bool {
        let tasks = &self.data_services.tasks;
        let Some((&target, _)) = tasks.image_imports.iter().find(|(_, import)| import.id == id) else { return false; };
        if !tasks.live_image_import(target) { return false; }
        let Some(import) = self.data_services.tasks.image_imports.get_mut(&target) else { return false; };
        if !import.delivered || !matches!((&import.phase, overwrite),
            (Phase::Select(_), false) | (Phase::Confirm(_), true)) { return false; }
        let phase = std::mem::replace(&mut import.phase, Phase::Finished);
        import.delivered = false;
        import.started = Instant::now();
        match complete(phase, &self.save_root) {
            Ok(Some(next)) => import.phase = next,
            Ok(None) => import.finish(&mut self.events, self.state.clock.frame, Ok("cancelled")),
            Err(error) => import.finish(&mut self.events, self.state.clock.frame, Err(error)),
        }
        true
    }

    pub fn cancel_host_image_imports(&mut self) {
        for import in self.data_services.tasks.image_imports.values_mut() {
            if !matches!(import.phase, Phase::Finished) {
                import.finish(&mut self.events, self.state.clock.frame, Ok("cancelled"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    fn player(root: &Path) -> Result<HeadlessPlayer> {
        let game = root.join("game");
        fs::create_dir_all(&game)?;
        HeadlessPlayer::open_with_save_root(game, root.join("profile"))
    }

    fn start(player: &mut HeadlessPlayer) -> Result<u32> {
        player.with_host(|host| {
            let target = host.create_task_object(60, 0, b"img import", b"")?;
            assert!(host.poll_image_import(target));
            host.start_image_import(target)?;
            host.start_image_import(target)?;
            Ok(target)
        })
    }

    fn select(player: &mut HeadlessPlayer) -> Result<u64> {
        let Some(HostImageImportRequest::Select { id, .. }) = player.take_host_image_import_request()
            else { bail!("missing selection request"); };
        assert!(player.take_host_image_import_request().is_none());
        Ok(id)
    }

    fn finish(player: &mut HeadlessPlayer, target: u32, expected: &str) -> Result<()> {
        let started = Instant::now();
        while !player.with_host(|host| Ok(host.poll_image_import(target)))? {
            ensure!(started.elapsed() < Duration::from_secs(5), "image import stalled");
            std::thread::sleep(Duration::from_millis(1));
        }
        let event = player.events.iter().rev().find(|event| event.kind == "image-import").context("receipt")?;
        assert!(event.detail.contains(&format!("outcome={expected}")), "{}", event.detail);
        Ok(())
    }

    #[test]
    fn image_import_cancellation_failure_and_retired_tasks_cannot_publish() -> Result<()> {
        let root = TempDir::new();
        let mut player = player(&root.0)?;
        let no_host = start(&mut player)?;
        finish(&mut player, no_host, "failed")?;
        player.enable_host_image_import();
        let cancel = start(&mut player)?;
        let id = select(&mut player)?;
        assert!(!player.complete_host_image_import_overwrite(id, Ok(true)));
        assert!(player.complete_host_image_import_selection(id, Ok(None)));
        finish(&mut player, cancel, "cancelled")?;
        let missing = start(&mut player)?;
        let id = select(&mut player)?;
        assert!(player.complete_host_image_import_selection(id, Ok(Some(root.0.join("missing.bmp")))));
        finish(&mut player, missing, "failed")?;
        let retired = start(&mut player)?;
        let old_id = select(&mut player)?;
        player.with_host(|host| {
            host.request_ordinary_task_delete(retired)?;
            assert!(host.poll_image_import(retired));
            assert!(host.update_ordinary_children(0, 1, 1, 4096)?);
            Ok(())
        })?;
        let current = start(&mut player)?;
        let new_id = select(&mut player)?;
        assert_eq!(current, retired, "test the same recycled task number");
        assert_ne!(old_id, new_id);
        assert!(!player.complete_host_image_import_selection(old_id, Ok(None)));
        assert!(!player.with_host(|host| Ok(host.poll_image_import(current)))?);
        player.cancel_host_image_imports();
        assert!(!player.complete_host_image_import_selection(new_id, Ok(None)));
        finish(&mut player, current, "cancelled")?;
        assert!(player.data_services.configuration.image_import_directory.is_none());
        Ok(())
    }

    #[test]
    fn image_import_serializes_picker_and_confirmation_but_releases_ui_during_copy() -> Result<()> {
        let root = TempDir::new();
        let mut player = player(&root.0)?;
        player.enable_host_image_import();
        let source = root.0.join("one.png");
        fs::write(&source, b"replacement")?;
        let directory = root.0.join("profile/imglib");
        fs::create_dir_all(&directory)?;
        fs::write(directory.join("one.png"), b"previous")?;
        let first = start(&mut player)?;
        let second = start(&mut player)?;
        let id = select(&mut player)?;
        assert!(player.complete_host_image_import_document(id, "one.png".into(), File::open(&source)?));
        assert!(matches!(player.take_host_image_import_request(),
            Some(HostImageImportRequest::ConfirmOverwrite { id: owner, .. }) if owner == id));
        assert!(player.take_host_image_import_request().is_none());
        assert!(!player.complete_host_image_import_selection(id, Ok(None)));
        assert!(player.complete_host_image_import_overwrite(id, Ok(true)));
        let other = select(&mut player)?;
        assert_ne!(id, other);
        assert!(!player.complete_host_image_import_overwrite(id, Ok(true)));
        assert!(player.complete_host_image_import_selection(other, Err("provider closed".into())));
        finish(&mut player, second, "failed")?;
        finish(&mut player, first, "copied")?;
        assert_eq!(fs::read(directory.join("one.png"))?, b"replacement");
        assert!(player.data_services.configuration.image_import_directory.is_none());

        let retired = start(&mut player)?;
        let old = select(&mut player)?;
        let next = start(&mut player)?;
        player.with_host(|host| Ok(host.request_ordinary_task_delete(retired)?))?;
        let active = select(&mut player)?;
        assert!(!player.complete_host_image_import_selection(old, Ok(None)));
        assert!(player.complete_host_image_import_selection(active, Ok(None)));
        finish(&mut player, next, "cancelled")?;
        Ok(())
    }

    #[test]
    fn image_import_selects_private_library_and_requires_current_overwrite_consent() -> Result<()> {
        let root = TempDir::new();
        fs::create_dir(root.0.join("game"))?;
        fs::write(root.0.join("game/startup.xml"), br#"<?xml version="1.0" encoding="UTF-8"?>
            <document><FOLDER><imglib>%save%\images</imglib></FOLDER></document>"#)?;
        let folder = root.0.join("A&B");
        fs::create_dir(&folder)?;
        let source = folder.join("example.PNG");
        fs::write(&source, b"original bytes")?;
        let destination = root.0.join("profile/images/example.PNG");
        let mut session = player(&root.0)?;
        session.enable_host_image_import();
        let first = start(&mut session)?;
        let id = select(&mut session)?;
        assert!(session.complete_host_image_import_selection(id, Ok(Some(source.clone()))));
        assert!(!session.complete_host_image_import_selection(id, Ok(None)));
        finish(&mut session, first, "copied")?;
        assert_eq!(fs::read(&destination)?, b"original bytes");
        session.persist_host_configuration()?;
        let xml = fs::read_to_string(root.0.join("profile/setup.xml"))?;
        assert!(xml.contains("A&amp;B"));
        let mut reopened = player(&root.0)?;
        assert_eq!(reopened.data_services.configuration.image_import_directory.as_ref(), Some(&folder));
        reopened.enable_host_image_import();
        fs::write(&source, b"updated")?;
        for accept in [false, true] {
            let target = start(&mut reopened)?;
            let id = select(&mut reopened)?;
            assert!(reopened.complete_host_image_import_document(id, "example.PNG".into(), File::open(&source)?));
            assert!(matches!(reopened.take_host_image_import_request(),
                Some(HostImageImportRequest::ConfirmOverwrite { id: token, destination: path })
                    if token == id && path == destination));
            assert!(reopened.complete_host_image_import_overwrite(id, Ok(accept)));
            assert!(!reopened.complete_host_image_import_overwrite(id, Ok(true)));
            finish(&mut reopened, target, if accept { "copied" } else { "cancelled" })?;
            let expected: &[u8] = if accept { b"updated" } else { b"original bytes" };
            assert_eq!(fs::read(&destination)?, expected);
        }
        assert!(!root.0.join("game/images").exists());
        Ok(())
    }

    #[test]
    fn image_import_staged_bytes_cannot_overwrite_a_late_file_or_survive_deletion() -> Result<()> {
        let root = TempDir::new();
        let source = root.0.join("photo.jpg");
        fs::write(&source, b"source")?;
        let private = root.0.join("profile");
        let destination = private.join("imglib/photo.jpg");
        let transfer = Transfer::new(&private, "imglib", Input::Path(source.clone()))?;
        let owner = Arc::new(());
        let staged = Staged::copy(transfer, &private, 1, &Arc::downgrade(&owner))?;
        fs::write(&destination, b"created later")?;
        assert!(staged.publish(&private).is_err());
        let mut player = player(&root.0)?;
        player.enable_host_image_import();
        let target = start(&mut player)?;
        let id = select(&mut player)?;
        assert!(player.complete_host_image_import_selection(id, Ok(Some(source))));
        assert!(matches!(player.take_host_image_import_request(), Some(HostImageImportRequest::ConfirmOverwrite { .. })));
        assert!(player.complete_host_image_import_overwrite(id, Ok(true)));
        player.with_host(|host| {
            host.request_ordinary_task_delete(target)?;
            assert!(host.poll_image_import(target));
            Ok(())
        })?;
        assert_eq!(fs::read(&destination)?, b"created later");
        Ok(())
    }

    #[test]
    #[ignore = "installed Grisaia Eden FHD and Sengoku EX1 KCS, private scratch profiles"]
    fn image_import_installed_kcs_drives_real_task_lifecycle() -> Result<()> {
        let games = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../games");
        for game in ["【PC】灰色的乐园 FHD", "戦国†恋姫EX壱 ～奥州の独眼竜編～ パッケージ版"] {
            let scratch = TempDir::new();
            let profile = scratch.0.join("profile");
            let source = scratch.0.join("photo.png");
            image::RgbImage::from_pixel(2, 1, image::Rgb([5, 37, 91])).save(&source)?;
            let mut player = HeadlessPlayer::open_with_save_root(games.join(game), &profile)?;
            ensure!(player.data_services.capability_resolver().has_image_import(), "{game}: wrapper pair missing");
            player.enable_host_image_import();
            player.load_entry("kcs.int/ImgImport.kcs")?;
            player.run_frames(4, 20_000)?;
            let id = select(&mut player)?;
            assert!(player.complete_host_image_import_selection(id, Ok(Some(source.clone()))));
            let deadline = Instant::now() + Duration::from_secs(10);
            while player.data_services.tasks.task_property(0) != Some(0) {
                ensure!(Instant::now() < deadline, "{game}: ImgImport did not finish");
                player.run_frames(1, 20_000)?;
                std::thread::yield_now();
            }
            player.run_frames(2, 20_000)?;
            let mut calls = player.events.iter().filter(|event| event.kind == "native-call");
            for native in [66, 1007, 1008, 67, 453] {
                assert!(calls.any(|event| event.detail.starts_with(&format!("index={native} "))), "{game}: {native}");
            }
            assert!(player.data_services.tasks.image_imports.is_empty());
            assert!(!player.scene_nodes.values().any(|node| node.kind == 60));
            assert_eq!(fs::read(profile.join("imglib/photo.png"))?, fs::read(source)?);
        }
        Ok(())
    }
}
