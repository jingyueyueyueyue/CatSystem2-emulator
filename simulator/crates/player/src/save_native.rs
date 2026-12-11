//! Container operations using the same image bytes and motion snapshots as
//! their producers. Copies never retain a pointer into another object's data.
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use cs2_formats::save::{CssEncoding, CssError};
use cs2_script::{NativeReturn, Result, Vm};
use super::{LoggingHost, native_state_error, read_u32};

#[path = "save_storage_space.rs"]
mod storage_space;

pub(super) type WriteResult = std::result::Result<anyhow::Result<()>, CssError>;

#[derive(Default)]
pub(super) struct SaveWrites {
    enabled: bool,
    pending: BTreeMap<u32, PendingWrite>,
    retiring: Vec<(PathBuf, Weak<AtomicBool>)>,
}

struct PendingWrite {
    path: PathBuf,
    source: WriteSource,
    lease: Arc<AtomicBool>,
    done: mpsc::Receiver<WriteResult>,
}

enum WriteSource {
    Slot,
    Legacy(String),
    Fes,
}

struct WriteJob {
    path: PathBuf,
    root: PathBuf,
    encoding: CssEncoding,
    preserve_timestamp: bool,
    lease: Weak<AtomicBool>,
    done: mpsc::Sender<WriteResult>,
}

impl SaveWrites {
    fn submit(&mut self, owner: u32, root: &Path, path: PathBuf, source: WriteSource, encoding: CssEncoding) {
        if self.pending.contains_key(&owner) { return; }
        let lease = Arc::new(AtomicBool::new(false));
        let (send, done) = mpsc::channel();
        let job = WriteJob { path: path.clone(), root: root.to_owned(), encoding,
            preserve_timestamp: matches!(source, WriteSource::Slot), lease: Arc::downgrade(&lease), done: send };
        use crate::resource_workers::{self, Priority};
        if resource_workers::submit(Priority::Demand, job, run_write).is_ok() {
            self.pending.insert(owner, PendingWrite { path, source, lease, done });
        }
    }

    pub(super) fn enabled(&self) -> bool { self.enabled }

    pub(super) fn submit_fes(&mut self, owner: u32, root: &Path, path: PathBuf, encoding: CssEncoding) {
        self.submit(owner, root, path, WriteSource::Fes, encoding);
    }

    fn take_result(&mut self, owner: u32, from_fes: bool) -> Option<std::task::Poll<(PendingWrite, WriteResult)>> {
        let pending = self.pending.get(&owner)?;
        if matches!(pending.source, WriteSource::Fes) != from_fes { return None; }
        let result = match pending.done.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return Some(std::task::Poll::Pending),
            Err(mpsc::TryRecvError::Disconnected) => Ok(Err(anyhow::anyhow!("save worker exited before completing"))),
        };
        self.pending.remove(&owner).map(|pending| std::task::Poll::Ready((pending, result)))
    }

    pub(super) fn take_fes_result(&mut self, owner: u32) -> Option<std::task::Poll<WriteResult>> {
        self.take_result(owner, true).map(|result| result.map(|(_, result)| result))
    }

    pub(super) fn cancel(&mut self, owner: u32) {
        if let Some(PendingWrite { path, lease, .. }) = self.pending.remove(&owner) {
            self.retiring.retain(|(_, write)| write.strong_count() != 0);
            let running = Arc::downgrade(&lease);
            drop(lease);
            // Queued work can no longer upgrade. A worker that already owns
            // the lease keeps this slot fenced until its durable write ends.
            if running.strong_count() != 0 { self.retiring.push((path, running)); }
        }
    }

    pub(super) fn busy(&self, path: &Path) -> bool {
        let same_slot = |saving: &Path| {
            if cfg!(windows) { saving.as_os_str().eq_ignore_ascii_case(path.as_os_str()) }
            else { saving == path }
        };
        self.pending.values().any(|pending| same_slot(&pending.path) && !pending.lease.load(Ordering::Acquire))
            || self.retiring.iter().any(|(saving, lease)| same_slot(saving)
                && lease.upgrade().is_some_and(|lease| !lease.load(Ordering::Acquire)))
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.retiring.iter().any(|(_, lease)| lease.strong_count() != 0)
    }
}

impl crate::HeadlessPlayer {
    /// Interactive hosts yield the writing native until its durable commit.
    pub fn enable_host_async_saves(&mut self) {
        self.data_services.save_writes.enabled = true;
        self.data_services.fes_save_cache.enable_prefetch();
    }
}

fn write_save(root: &Path, path: &Path, encoding: &CssEncoding, preserve_timestamp: bool) -> WriteResult {
    let bytes = encoding.to_css()?;
    Ok((|| -> anyhow::Result<()> {
        // A queued write may have waited while a parent directory changed.
        let name = path.strip_prefix(root)?.to_str().context("save filename is not valid text")?;
        let checked = super::save_path(root, name)?;
        let path = checked.as_path();
        if !preserve_timestamp {
            fs::create_dir_all(root).with_context(|| format!("create save directory {}", root.display()))?;
            return cs2_runtime::write_private_file(path, &bytes)
                .with_context(|| format!("write save file {}", path.display()));
        }
        storage_space::require_available_space(root, bytes.len())?;
        let previous = match fs::metadata(path) {
            Ok(metadata) => Some(metadata.modified()?),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        fs::create_dir_all(root)?;
        // The wrapper preserves the previous slot's last-write time.
        if let Some(time) = previous {
            cs2_runtime::write_private_file_with_modified_time(path, &bytes, time)?;
        } else {
            cs2_runtime::write_private_file(path, &bytes)?;
        }
        Ok(())
    })())
}

fn run_write(job: WriteJob) {
    struct MarkComplete(Arc<AtomicBool>);
    impl Drop for MarkComplete {
        fn drop(&mut self) { self.0.store(true, Ordering::Release); }
    }

    let Some(lease) = job.lease.upgrade() else { return; };
    let completion = MarkComplete(lease);
    let result = write_save(&job.root, &job.path, &job.encoding, job.preserve_timestamp);
    // A reader can run before the suspended writer is scheduled again.
    drop(completion);
    let _ = job.done.send(result);
}

pub(super) fn remove_slot(path: &Path) -> anyhow::Result<bool> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    #[cfg(windows)]
    let original_permissions = if metadata.permissions().readonly() {
        let original = metadata.permissions();
        let mut permissions = original.clone();
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
        Some(original)
    } else {
        None
    };
    #[cfg(not(windows))]
    let _ = metadata;
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            #[cfg(windows)]
            if let Some(original) = original_permissions {
                fs::set_permissions(path, original)
                    .with_context(|| format!("restore save slot attributes after deletion failed: {error}"))?;
            }
            Err(error.into())
        }
    }
}

impl LoggingHost<'_> {
    fn poll_save_write(&mut self, owner: u32) -> Option<Result<NativeReturn>> {
        let std::task::Poll::Ready((pending, result)) = self.data_services.save_writes.take_result(owner, false)? else {
            return Some(Ok(NativeReturn::Retry));
        };
        Some(match pending.source {
            WriteSource::Legacy(filename) => result.map_err(|_| super::audio_script_error("CSS serialization failed"))
                .map(|written| self.finish_legacy_save(&filename, written)),
            WriteSource::Slot => self.finish_save_write(&pending.path, result),
            WriteSource::Fes => Err(native_state_error("native save attempted to take an FES write")),
        })
    }

    pub(super) fn legacy_data_save_native(&mut self, handle: u32, address: u32, vm: &Vm) -> Result<NativeReturn> {
        let owner = self.execution.current_task_id;
        if let Some(result) = self.poll_save_write(owner) { return result; }
        if handle == 0 { return Ok(NativeReturn::Value(0)); }
        let file = self.storage.css_handles.get(&handle)
            .ok_or_else(|| super::audio_script_error("CSS handle is invalid"))?;
        let filename_source = vm.read_string(address)?;
        let expanded = super::expand_kcs_format(vm, &filename_source, 0)?;
        let filename = self.execution.text_encoding.decode(super::trim_nul(&expanded));
        if self.data_services.save_writes.enabled {
            let path = match super::save_path(self.storage.save_root, &filename) {
                Ok(path) => path,
                Err(error) => return Ok(self.finish_legacy_save(&filename, Err(error))),
            };
            if !self.data_services.save_writes.busy(&path) {
                let encoding = file.encoding().map_err(|_| super::audio_script_error("CSS serialization failed"))?;
                self.data_services.save_writes.submit(owner, self.storage.save_root, path, WriteSource::Legacy(filename), encoding);
            }
            return Ok(NativeReturn::Retry);
        }
        let data = file.to_css().map_err(|_| super::audio_script_error("CSS serialization failed"))?;
        let result = super::write_save_css(self.storage.save_root, &filename, &data);
        Ok(self.finish_legacy_save(&filename, result))
    }

    fn finish_legacy_save(&mut self, filename: &str, result: anyhow::Result<()>) -> NativeReturn {
        if let Err(error) = result {
            self.observation.events.push(super::LogicEvent { frame: self.observation.frame, kind: "save-file-error".into(),
                detail: format!("native245 {filename:?}: {error:#}") });
            return NativeReturn::Value(0);
        }
        NativeReturn::Value(1)
    }

    pub(super) fn save_file_native(&mut self, index: u32, arguments: &[u8], vm: &Vm) -> Result<NativeReturn> {
        let owner = self.execution.current_task_id;
        if index == 1031 && let Some(result) = self.poll_save_write(owner) { return result; }
        let address = if index == 990 { read_u32(arguments, 0)? } else {
            let handle = read_u32(arguments, 0)?;
            if handle == 0 { return Ok(NativeReturn::Value(0)); }
            if !self.storage.css_handles.contains_key(&handle) {
                return Err(native_state_error("native 1031 invalid/wrong-type CSS container"));
            }
            read_u32(arguments, 4)?
        };
        let name = super::expand_kcs_format(vm, &vm.read_string(address)?, 0)?;
        let name = super::trim_nul(&name);
        if name.len() >= 1024 { return Err(native_state_error("save filename exceeds its original conversion buffer")); }
        let name = super::ScriptTextEncoding::Cp932.decode(name);
        let path = super::save_path(self.storage.save_root, &name)
            .map_err(|_| native_state_error("save filename is outside the private save directory"))?;
        if self.data_services.save_writes.busy(&path) {
            return Ok(NativeReturn::Retry);
        }
        if index == 990 {
            if let Err(error) = remove_slot(&path) {
                self.observation.events.push(super::LogicEvent { frame: self.observation.frame, kind: "save-file-error".into(),
                    detail: format!("native990 {}: {error:#}", path.display()) });
            }
            return Ok(NativeReturn::Continue);
        }
        let encoding = self.storage.css_handles[&read_u32(arguments, 0)?].encoding()
            .map_err(|_| native_state_error("native 1031 CSS serialization failed"))?;
        if self.data_services.save_writes.enabled {
            self.data_services.save_writes.submit(owner, self.storage.save_root, path, WriteSource::Slot, encoding);
            return Ok(NativeReturn::Retry);
        }
        self.finish_save_write(&path, write_save(self.storage.save_root, &path, &encoding, true))
    }

    fn finish_save_write(&mut self, path: &Path, result: WriteResult) -> Result<NativeReturn> {
        let result = result.map_err(|_| native_state_error("native 1031 CSS serialization failed"))?;
        match result {
            Ok(()) => Ok(NativeReturn::Value(1)),
            Err(error) => {
                self.observation.events.push(super::LogicEvent { frame: self.observation.frame, kind: "save-file-error".into(),
                    detail: format!("native1031 {}: {error:#}", path.display()) });
                Ok(NativeReturn::Value(0))
            }
        }
    }

    pub(super) fn append_data_object_native(&mut self, arguments: &[u8]) -> Result<NativeReturn> {
        let container = read_u32(arguments, 0)?;
        if container == 0 { return Ok(NativeReturn::Value(0)); }
        let record = read_u32(arguments, 4)?;
        let source = read_u32(arguments, 8)?;
        if source == 0 { return Ok(NativeReturn::Value(0)); }
        let bytes = if let Some(snapshot) = self.storage.motion_snapshots.get(&source) {
            snapshot.storage.get(..snapshot.size)
                .ok_or_else(|| native_state_error("motion snapshot size exceeds its storage"))?.to_vec()
        } else {
            self.data_services.ordinary.raw_image(source)?
        };
        self.storage.css_handles.get_mut(&container)
            .ok_or_else(|| native_state_error("native 387 has an invalid/wrong-type data container"))?
            .append(record, &bytes)
            .map_err(|_| native_state_error("native 387 data-container append failed"))?;
        Ok(NativeReturn::Value(1))
    }

    pub(super) fn clone_data_container_native(&mut self, arguments: &[u8]) -> Result<NativeReturn> {
        let source = read_u32(arguments, 0)?;
        if source == 0 { return Ok(NativeReturn::Value(0)); }
        let container = self.storage.css_handles.get(&source)
            .ok_or_else(|| native_state_error("native 390 has an invalid/wrong-type data container"))?
            .try_clone_container()
            .map_err(|_| native_state_error("native 390 container clone failed"))?;
        let handle = self.allocate_handle();
        self.storage.css_handles.insert(handle, container);
        Ok(NativeReturn::Value(handle))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::HeadlessPlayer;
    use cs2_formats::CssFile;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;

    struct TestRoot(PathBuf);

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn interactive_save_native_writes_the_captured_container_and_retries_until_committed() -> anyhow::Result<()> {
        let root = TestRoot(std::env::temp_dir().join(format!(
            "cs2-async-native-save-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
        )));
        fs::create_dir(&root.0)?;
        let mut player = HeadlessPlayer::open_with_save_root(&root.0, &root.0)?;
        player.enable_host_async_saves();
        let program = cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 0)?;
        let mut vm = Vm::from_program(program)?;
        let address = vm.allocate_region(b"save0000.dat\0")?;
        let mut css = CssFile::new(2);
        css.append(1, b"captured")?;
        player.css_handles.insert(1, css);
        let mut arguments = [0; 8];
        arguments[..4].copy_from_slice(&1u32.to_le_bytes());
        arguments[4..].copy_from_slice(&address.to_le_bytes());
        let call = |player: &mut HeadlessPlayer| {
            player.with_host(|host| Ok(host.save_file_native(1031, &arguments, &vm)?))
        };
        assert_eq!(call(&mut player)?, NativeReturn::Retry);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !player.data_services.save_writes.has_pending() {
            assert!(std::time::Instant::now() < deadline);
            assert_eq!(call(&mut player)?, NativeReturn::Retry);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        player.css_handles.get_mut(&1).unwrap().append(2, b"later")?;
        loop {
            match call(&mut player)? {
                NativeReturn::Value(1) => break,
                NativeReturn::Retry if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                result => anyhow::bail!("unexpected async save result: {result:?}"),
            }
        }
        let written = CssFile::parse(&fs::read(root.0.join("save0000.dat"))?)?;
        assert_eq!(written.record(1), Some(b"captured".as_slice()));
        assert_eq!(written.record(2), None);
        assert!(!player.data_services.save_writes.has_pending());
        Ok(())
    }

    #[test]
    fn save_native_keeps_locked_slot_and_retries_after_release() -> anyhow::Result<()> {
        let root = TestRoot(std::env::temp_dir().join(format!(
            "cs2-native-save-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
        )));
        fs::create_dir(&root.0)?;
        let mut player = HeadlessPlayer::open_with_save_root(&root.0, &root.0)?;
        let path = root.0.join("save0000.dat");
        let original = CssFile::new(1).to_css()?;
        fs::write(&path, &original)?;
        let modified = fs::metadata(&path)?.modified()?;

        let program = cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 0)?;
        let mut vm = Vm::from_program(program)?;
        let address = vm.allocate_region(b"save0000.dat\0")?;
        let filename = address.to_le_bytes();
        let handle = 1u32;
        let arguments = [handle.to_le_bytes(), filename].concat();
        let call = |player: &mut HeadlessPlayer, index, args: &[u8]| {
            player.with_host(|host| Ok(host.save_file_native(index, args, &vm)?))
        };
        player.css_handles.insert(handle, CssFile::new(2));

        // Permit reads and writes through the open handle, but prevent file
        // replacement and deletion until the other owner releases it.
        let lock = OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(&path)?;
        assert_eq!(call(&mut player, 1031, &arguments)?, NativeReturn::Value(0));
        assert_eq!(call(&mut player, 990, &filename)?, NativeReturn::Continue);
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::metadata(&path)?.modified()?, modified);
        assert_eq!(fs::read_dir(&root.0)?.count(), 1);
        assert_eq!(player.events().iter().filter(|event| event.kind == "save-file-error").count(), 2);
        drop(lock);

        assert_eq!(call(&mut player, 1031, &arguments)?, NativeReturn::Value(1));
        assert_eq!(CssFile::parse(&fs::read(&path)?)?.tag, 2);
        assert_eq!(fs::metadata(&path)?.modified()?, modified);
        assert_eq!(call(&mut player, 990, &filename)?, NativeReturn::Continue);
        assert_eq!(call(&mut player, 990, &filename)?, NativeReturn::Continue);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn legacy_save_retries_with_the_captured_bytes_and_updates_slot_time() -> anyhow::Result<()> {
        use std::time::{Duration, Instant, UNIX_EPOCH};

        let root = crate::tests::TempDir::new();
        let mut player = HeadlessPlayer::open_with_save_root(&root.0, &root.0)?;
        player.enable_host_async_saves();
        let file = CssFile::new(9);
        player.css_handles.insert(1, file);
        let path = root.0.join("save0000.dat");
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        cs2_runtime::write_private_file_with_modified_time(&path, &CssFile::new(2).to_css()?, modified)?;
        let mut vm = Vm::from_program(cs2_script::KcsProgram::from_code(&[0x3b], Vec::new(), 0)?)?;
        let address = vm.allocate_region(b"SAVE0000.DAT\0")?;
        let call = |player: &mut HeadlessPlayer| player.with_host(|host| Ok(host.legacy_data_save_native(1, address, &vm)?));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !player.data_services.save_writes.has_pending() {
            assert_eq!(call(&mut player)?, NativeReturn::Retry);
            assert!(Instant::now() < deadline, "legacy write was not admitted");
            std::thread::yield_now();
        }
        player.css_handles.remove(&1);
        while player.data_services.save_writes.busy(&path) {
            assert!(Instant::now() < deadline, "legacy write did not release its slot");
            std::thread::yield_now();
        }
        assert!(player.data_services.save_writes.has_pending());
        assert_eq!(CssFile::parse(&fs::read(&path)?)?.tag, 9);
        loop {
            match call(&mut player)? {
                NativeReturn::Value(1) => break,
                NativeReturn::Retry if Instant::now() < deadline => std::thread::yield_now(),
                value => anyhow::bail!("unexpected legacy write result: {value:?}"),
            }
        }
        assert_eq!(CssFile::parse(&fs::read(&path)?)?.tag, 9);
        assert_ne!(fs::metadata(&path)?.modified()?, modified);
        Ok(())
    }
}
