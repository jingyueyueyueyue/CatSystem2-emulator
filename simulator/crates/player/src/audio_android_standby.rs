//! Short-lived idle AAudio leases owned by their worker until handoff.
use super::{
    AAudioStream_getFramesRead, AAudioStream_getFramesWritten, AAudioStream_getState, OPEN, Output,
};
use std::sync::{
    Arc, mpsc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

const WARMING: u8 = 0;
const READY: u8 = 1;
const DONE: u8 = 2;
const CLAIM_TIMEOUT: Duration = Duration::from_millis(7);
const KEEP_ALIVE: Duration = Duration::from_secs(2);
const OPEN_POLL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(crate) struct StandbyPool {
    devices: Vec<Standby>,
}

impl StandbyPool {
    pub(crate) fn prepare(&mut self, rate: u32, channels: u8) {
        if !matches!((rate, channels), (44_100 | 48_000, 1 | 2) | (22_050, 1)) {
            return;
        }
        self.devices.retain(|standby| !standby.done());
        if let Some(standby) = self.devices.iter().find(|s| s.matches_format(rate, channels)) {
            standby.extend();
        } else if let Some(standby) = Standby::spawn(rate, channels) {
            self.devices.push(standby);
        }
    }

    pub(crate) fn take(&mut self, rate: u32, channels: u8) -> Option<Standby> {
        self.devices.iter().position(|standby| standby.ready_for(rate, channels))
            .map(|index| self.devices.swap_remove(index))
    }
}

pub(crate) struct Standby {
    format: (u32, u8),
    flags: Arc<Flags>,
    claim: mpsc::Sender<mpsc::SyncSender<Option<Output>>>,
}

struct Flags {
    state: AtomicU8,
    extend: AtomicBool,
}

impl Standby {
    fn spawn(rate: u32, channels: u8) -> Option<Self> {
        let (claim, commands) = mpsc::channel();
        let flags = Arc::new(Flags {
            state: AtomicU8::new(WARMING),
            extend: AtomicBool::new(false),
        });
        let worker_flags = flags.clone();
        crate::audio_workers::submit(crate::audio_workers::Kind::Standby, move || {
            let _ = run_opened(rate, channels, &commands, &worker_flags);
            worker_flags.state.store(DONE, Ordering::Release);
        }).ok()?;
        Some(Self { format: (rate, channels), flags, claim })
    }

    pub(crate) fn ready_for(&self, rate: u32, channels: u8) -> bool {
        self.format == (rate, channels) && self.flags.state.load(Ordering::Acquire) == READY
    }

    pub(crate) fn done(&self) -> bool {
        self.flags.state.load(Ordering::Acquire) == DONE
    }

    pub(crate) fn matches_format(&self, rate: u32, channels: u8) -> bool {
        self.format == (rate, channels)
    }

    pub(crate) fn extend(&self) {
        self.flags.extend.store(true, Ordering::Release);
    }

    pub(crate) fn claim(self) -> Option<Output> {
        if self.flags.state.load(Ordering::Acquire) != READY {
            return None;
        }
        let (reply, result) = mpsc::sync_channel(1);
        self.claim.send(reply).ok()?;
        result.recv_timeout(CLAIM_TIMEOUT).ok().flatten()
    }
}

type ClaimReceiver = mpsc::Receiver<mpsc::SyncSender<Option<Output>>>;

fn run_opened(
    rate: u32,
    channels: u8,
    commands: &ClaimReceiver,
    flags: &Flags,
) -> cs2_runtime::RuntimeResult<()> {
    flags.state.store(WARMING, Ordering::Release);
    if matches!(commands.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
        return Ok(());
    }
    let mut output = Output::open_pcm(rate, channels)?;
    let mut deadline = Instant::now() + KEEP_ALIVE;
    while Instant::now() < deadline && output.can_activate_opened() {
        if flags.extend.swap(false, Ordering::AcqRel) {
            deadline = Instant::now() + KEEP_ALIVE;
        }
        flags.state.store(READY, Ordering::Release);
        match commands.recv_timeout(OPEN_POLL) {
            Ok(reply) => {
                let staged = if output.can_activate_opened() {
                    output.staged_device = true;
                    Some(output)
                } else {
                    None
                };
                let _ = reply.send(staged);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

impl Output {
    pub(super) fn can_activate_opened(&mut self) -> bool {
        self.validate_device().is_ok_and(|stream| unsafe {
            AAudioStream_getState(stream.as_ptr()) == OPEN
                && AAudioStream_getFramesRead(stream.as_ptr()) == 0
                && AAudioStream_getFramesWritten(stream.as_ptr()) == 0
        })
    }
}
