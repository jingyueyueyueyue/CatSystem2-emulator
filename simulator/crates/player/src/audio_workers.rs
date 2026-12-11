//! Reuses audio workers across preparation, playback and standby. A running
//! stream keeps its worker until it closes, including while paused.
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MAX_STANDBY: usize = 2;
const MAX_IDLE: usize = 8;
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Material,
    Playback,
    #[cfg(any(target_os = "android", test))]
    Standby,
}

impl Kind {
    fn is_standby(self) -> bool {
        match self {
            Self::Material | Self::Playback => false,
            #[cfg(any(target_os = "android", test))]
            Self::Standby => true,
        }
    }
}

#[derive(Default)]
struct Completion {
    done: Mutex<bool>,
    changed: Condvar,
}

pub(super) struct Worker(Arc<Completion>);

impl Worker {
    pub(super) fn is_finished(&self) -> bool {
        *self.0.done.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn join(self) {
        let state = self.0.done.lock().unwrap_or_else(|error| error.into_inner());
        let _state = self.0.changed.wait_while(state, |done| !*done)
            .unwrap_or_else(|error| error.into_inner());
    }
}

struct Work {
    run: Box<dyn FnOnce() + Send + 'static>,
    completion: Arc<Completion>,
    standby: bool,
}

struct State {
    queued: VecDeque<Work>,
    threads: usize,
    busy: usize,
    standby: usize,
}

struct Pool {
    state: Mutex<State>,
    changed: Condvar,
}

static POOL: Pool = Pool {
    state: Mutex::new(State { queued: VecDeque::new(), threads: 0, busy: 0, standby: 0 }),
    changed: Condvar::new(),
};

pub(super) fn submit(kind: Kind, run: impl FnOnce() + Send + 'static) -> io::Result<Worker> {
    POOL.submit(kind, run)
}

impl Pool {
    fn submit(&'static self, kind: Kind, run: impl FnOnce() + Send + 'static) -> io::Result<Worker> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let standby = kind.is_standby();
        if standby && state.standby == MAX_STANDBY {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "AAudio standby capacity reached"));
        }
        // Reserve one worker per admitted job. Long-lived playback/standby
        // jobs cannot make another channel wait for their stream to close.
        if state.threads == state.busy + state.queued.len() {
            std::thread::Builder::new().name("cs2-audio-worker".into()).spawn(move || self.run())?;
            state.threads += 1;
        }
        state.standby += usize::from(standby);
        let completion = Arc::new(Completion::default());
        state.queued.push_back(Work { run: Box::new(run), completion: completion.clone(), standby });
        self.changed.notify_one();
        Ok(Worker(completion))
    }

    fn run(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            let Some(work) = state.queued.pop_front() else {
                if state.threads - state.busy > MAX_IDLE {
                    state.threads -= 1;
                    return;
                }
                let (next, wait) = self.changed.wait_timeout_while(state, IDLE_TIMEOUT, |state| state.queued.is_empty())
                    .unwrap_or_else(|error| error.into_inner());
                state = next;
                if wait.timed_out() && state.queued.is_empty() {
                    state.threads -= 1;
                    return;
                }
                continue;
            };
            state.busy += 1;
            drop(state);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work.run));
            state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.busy -= 1;
            state.standby -= usize::from(work.standby);
            let mut done = work.completion.done.lock().unwrap_or_else(|error| error.into_inner());
            *done = true;
            work.completion.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn busy_standby_and_material_keep_playback_capacity_available() -> io::Result<()> {
        let start_blocked = |kind| {
            let (release, gate) = mpsc::channel::<()>();
            let worker = submit(kind, move || { let _ = gate.recv(); })?;
            Ok::<_, io::Error>((worker, release))
        };
        let (standby_a, release_a) = start_blocked(Kind::Standby)?;
        let (standby_b, release_b) = start_blocked(Kind::Standby)?;
        assert!(matches!(submit(Kind::Standby, || {}), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
        let (material, release_material) = start_blocked(Kind::Material)?;

        let (entered, running) = mpsc::channel();
        let playback = submit(Kind::Playback, move || { let _ = entered.send(()); })?;
        running.recv_timeout(Duration::from_secs(2)).expect("playback is admitted while other jobs run");
        playback.join();
        assert!(!standby_a.is_finished());
        assert!(!material.is_finished());
        drop((release_a, release_b, release_material));
        standby_a.join();
        standby_b.join();
        material.join();

        submit(Kind::Standby, || {})?.join();
        Ok(())
    }
}
