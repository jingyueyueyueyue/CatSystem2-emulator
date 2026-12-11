use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const COALESCE_WINDOW: Duration = Duration::from_millis(2);
type DirectoryIdentity = (u64, u64);

#[derive(Default)]
struct Coordinator {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    preparing: usize,
    syncing: bool,
    next: Option<Arc<Batch>>,
}

struct Batch {
    deadline: Instant,
    result: OnceLock<io::Result<()>>,
}

pub(super) struct DirectoryWrite {
    directory: File,
    identity: DirectoryIdentity,
    coordinator: Arc<Coordinator>,
    preparing: bool,
}

impl DirectoryWrite {
    pub(super) fn begin(path: &Path) -> io::Result<Self> {
        static DIRECTORIES: OnceLock<Mutex<HashMap<DirectoryIdentity, Weak<Coordinator>>>> = OnceLock::new();
        let directory = File::open(path)?;
        let metadata = directory.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        let coordinator = {
            let mut directories = DIRECTORIES.get_or_init(Mutex::default).lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            directories.retain(|_, value| value.strong_count() != 0);
            let entry = directories.entry(identity).or_default();
            if let Some(coordinator) = entry.upgrade() {
                coordinator
            } else {
                let coordinator = Arc::new(Coordinator::default());
                *entry = Arc::downgrade(&coordinator);
                coordinator
            }
        };
        coordinator.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).preparing += 1;
        Ok(Self { directory, identity, coordinator, preparing: true })
    }

    pub(super) fn finish(self, path: &Path) -> io::Result<()> {
        let current = std::fs::metadata(path)?;
        if self.identity != (current.dev(), current.ino()) {
            // The parent changed during publication. Synchronize both the
            // opened directory and the one now reachable by the save path.
            self.directory.sync_all()?;
            return File::open(path)?.sync_all();
        }
        self.finish_with(File::sync_all)
    }

    fn finish_with(mut self, sync: impl FnOnce(&File) -> io::Result<()>) -> io::Result<()> {
        let coordinator = &self.coordinator;
        let mut state = coordinator.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.preparing = false;
        state.preparing -= 1;
        let batch = Arc::clone(state.next.get_or_insert_with(|| Arc::new(Batch {
            deadline: Instant::now() + COALESCE_WINDOW,
            result: OnceLock::new(),
        })));
        coordinator.changed.notify_all();
        loop {
            if let Some(result) = batch.result.get() {
                return result.as_ref().copied().map_err(copy_error);
            }
            if state.syncing {
                state = coordinator.changed.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            }
            // A lone write can sync immediately. Give an already active peer
            // a bounded chance to finish its rename and join the same batch.
            let wait = batch.deadline.saturating_duration_since(Instant::now());
            if state.preparing != 0 && !wait.is_zero() {
                (state, _) = coordinator.changed.wait_timeout(state, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            }
            state.syncing = true;
            state.next = None;
            drop(state);
            // Every joined rename precedes this point. A later rename goes
            // into a fresh batch even when this fsync might also cover it.
            let result = sync(&self.directory);
            let caller_result = result.as_ref().copied().map_err(copy_error);
            let mut state = coordinator.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = batch.result.set(result);
            state.syncing = false;
            coordinator.changed.notify_all();
            return caller_result;
        }
    }
}

impl Drop for DirectoryWrite {
    fn drop(&mut self) {
        if self.preparing {
            let mut state = self.coordinator.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.preparing -= 1;
            self.coordinator.changed.notify_all();
        }
    }
}

fn copy_error(error: &io::Error) -> io::Error {
    error.raw_os_error().map_or_else(|| io::Error::new(error.kind(), error.to_string()), io::Error::from_raw_os_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn queued_renames_share_one_sync_and_its_error() {
        let coordinator = Arc::new(Coordinator::default());
        let write = || {
            let directory = File::open(".").unwrap();
            let metadata = directory.metadata().unwrap();
            coordinator.state.lock().unwrap().preparing += 1;
            DirectoryWrite {
                directory,
                identity: (metadata.dev(), metadata.ino()),
                coordinator: Arc::clone(&coordinator),
                preparing: true,
            }
        };
        let count = AtomicUsize::new(0);
        let fail_sync = |_: &File| {
            count.fetch_add(1, Ordering::Relaxed);
            Err(io::Error::from_raw_os_error(28))
        };
        let (first_started, running) = sync_channel(0);
        let (release_first, finishing) = sync_channel(0);
        std::thread::scope(|scope| {
            let first = write();
            let active = scope.spawn(move || first.finish_with(|_| {
                first_started.send(()).unwrap();
                finishing.recv().unwrap();
                Ok(())
            }));
            running.recv().unwrap();
            let (second, third) = (write(), write());
            let second = scope.spawn(|| second.finish_with(fail_sync));
            let third = scope.spawn(|| third.finish_with(fail_sync));
            let mut state = coordinator.state.lock().unwrap();
            while state.preparing != 0 {
                state = coordinator.changed.wait(state).unwrap();
            }
            assert_eq!(count.load(Ordering::Relaxed), 0);
            drop(state);
            release_first.send(()).unwrap();
            active.join().unwrap().unwrap();
            for writer in [second, third] {
                assert_eq!(writer.join().unwrap().unwrap_err().raw_os_error(), Some(28));
            }
        });
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}
