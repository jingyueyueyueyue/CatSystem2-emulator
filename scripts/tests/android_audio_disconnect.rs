//! Fault injection against the production AAudio output, using a deterministic
//! device ABI. No Android device or decoder is needed for this regression.
#![allow(dead_code, unused_imports, non_snake_case)]
extern crate self as cs2_runtime;
use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_void};
use std::sync::{Arc, Mutex, LazyLock};
use std::time::Duration;

#[derive(Debug)]
pub enum RuntimeError { Host(String), AudioStartTimeout(String) }
pub type RuntimeResult<T> = Result<T, RuntimeError>;
mod media_process {
    pub fn error(cause: impl std::fmt::Display) -> crate::RuntimeError {
        crate::RuntimeError::Host(cause.to_string())
    }
}
mod perf_detail { pub mod audio {
    pub struct Timing { pub id: u64, pub channel: u32 }
    impl Timing {
        pub fn name(&self) -> &str { "test" }
        pub fn elapsed(&self) -> std::time::Duration { std::time::Duration::ZERO }
    }
    pub type Shared = std::sync::Arc<Timing>;
    pub enum Stage { Request, Confirm, ConfirmExpand, ConfirmPump, StateWait, Close }
    impl Stage { pub fn begin(self) {} }
    pub fn active() -> Option<Shared> { None }
} }
mod movie_audio {
    use crate::RuntimeResult;
    pub trait MovieAudioOutput: Send {
        fn submit(&mut self, samples: &[i16]) -> RuntimeResult<bool>;
        fn position_seconds(&mut self) -> RuntimeResult<f64>;
        fn checkpoint_position_frames(&mut self) -> RuntimeResult<u64>;
        fn drained(&mut self) -> RuntimeResult<bool>;
        fn pause(&mut self, paused: bool) -> RuntimeResult<()>;
        fn start_with_acknowledgement(&mut self, acknowledge: &mut dyn FnMut() -> bool) -> RuntimeResult<bool>;
        fn stop(&mut self) -> RuntimeResult<()>;
    }
}
// The standby lease joins the shared audio worker pool.
#[path = "../../simulator/crates/player/src/audio_workers.rs"]
mod audio_workers;
#[path = "../../simulator/crates/player/src/audio_android.rs"]
mod audio_android;
use audio_android::Output;
use movie_audio::MovieAudioOutput;

#[derive(Default)]
struct Device {
    rate: i32, channels: i32, state: i32, read: i64, written: i64,
    pcm: Vec<i16>, closes: usize,
}
#[derive(Default)]
struct Driver {
    devices: HashMap<usize, Device>, next: usize, rate: i32, channels: i32,
    writes: VecDeque<i32>, start_fail: Option<i32>, pause_fail: Option<i32>,
    wait_disconnect: bool, start_transition: bool, always_disconnect: bool,
}
static DRIVER: LazyLock<Mutex<Driver>> = LazyLock::new(|| Mutex::new(Driver::default()));
fn reset() { *DRIVER.lock().unwrap() = Driver::default(); }
fn latest() -> usize { DRIVER.lock().unwrap().next }
fn disconnect() {
    let mut driver = DRIVER.lock().unwrap();
    let id = driver.next;
    driver.devices.get_mut(&id).unwrap().state = 13;
}
fn consume(frames: i64) {
    let mut driver = DRIVER.lock().unwrap();
    let id = driver.next;
    let device = driver.devices.get_mut(&id).unwrap();
    device.read = (device.read + frames).min(device.written);
}
fn pcm() -> Vec<i16> {
    let driver = DRIVER.lock().unwrap();
    driver.devices[&driver.next].pcm.clone()
}
fn output(channels: u8) -> Output { Output::open_pcm(48_000, channels).unwrap() }
fn assert_closed_once() {
    assert!(DRIVER.lock().unwrap().devices.values().all(|device| device.closes == 1));
}

#[unsafe(no_mangle)]
unsafe extern "C" fn AAudio_createStreamBuilder(out: *mut *mut c_void) -> i32 {
    unsafe { *out = 1usize as *mut c_void; } 0
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStreamBuilder_delete(_: *mut c_void) -> i32 { 0 }
macro_rules! setter {
    ($name:ident) => { #[unsafe(no_mangle)] unsafe extern "C" fn $name(_: *mut c_void, _: i32) {} };
}
setter!(AAudioStreamBuilder_setDirection);
setter!(AAudioStreamBuilder_setSharingMode);
setter!(AAudioStreamBuilder_setPerformanceMode);
setter!(AAudioStreamBuilder_setFormat);
setter!(AAudioStreamBuilder_setBufferCapacityInFrames);
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStreamBuilder_setSampleRate(_: *mut c_void, value: i32) {
    DRIVER.lock().unwrap().rate = value;
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStreamBuilder_setChannelCount(_: *mut c_void, value: i32) {
    DRIVER.lock().unwrap().channels = value;
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStreamBuilder_openStream(_: *mut c_void, out: *mut *mut c_void) -> i32 {
    let mut driver = DRIVER.lock().unwrap();
    driver.next += 1;
    let id = driver.next;
    let device = Device { rate: driver.rate, channels: driver.channels, state: 2, ..Device::default() };
    driver.devices.insert(id, device);
    unsafe { *out = id as *mut c_void; } 0
}
macro_rules! getter {
    ($name:ident, $field:ident, $ty:ty) => {
        #[unsafe(no_mangle)] unsafe extern "C" fn $name(stream: *mut c_void) -> $ty {
            DRIVER.lock().unwrap().devices[&(stream as usize)].$field
        }
    };
}
getter!(AAudioStream_getSampleRate, rate, i32);
getter!(AAudioStream_getChannelCount, channels, i32);
getter!(AAudioStream_getFramesRead, read, i64);
getter!(AAudioStream_getFramesWritten, written, i64);
getter!(AAudioStream_getState, state, i32);
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_getFormat(_: *mut c_void) -> i32 { 1 }
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_getXRunCount(_: *mut c_void) -> i32 { 0 }
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_getBufferCapacityInFrames(_: *mut c_void) -> i32 { 4800 }
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_setBufferSizeInFrames(_: *mut c_void, frames: i32) -> i32 { frames }
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_write(stream: *mut c_void, data: *const i16, frames: i32, _: i64) -> i32 {
    let mut driver = DRIVER.lock().unwrap();
    let count = if driver.always_disconnect { -899 } else { driver.writes.pop_front().unwrap_or(frames).min(frames) };
    let device = driver.devices.get_mut(&(stream as usize)).unwrap();
    assert_eq!(device.closes, 0, "write used a closed stream");
    if count == -899 { device.state = 13; }
    if count <= 0 { return count; }
    assert_ne!(device.state, 13);
    device.pcm.extend_from_slice(unsafe { std::slice::from_raw_parts(data, count as usize * device.channels as usize) });
    device.written += i64::from(count);
    count
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_requestStart(stream: *mut c_void) -> i32 {
    let mut driver = DRIVER.lock().unwrap();
    let failure = driver.start_fail.take();
    let transition = driver.start_transition;
    let device = driver.devices.get_mut(&(stream as usize)).unwrap();
    if let Some(code) = failure { device.state = 13; return code; }
    device.state = if transition { 3 } else { 4 }; 0
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_requestPause(stream: *mut c_void) -> i32 {
    let mut driver = DRIVER.lock().unwrap();
    let failure = driver.pause_fail.take();
    let device = driver.devices.get_mut(&(stream as usize)).unwrap();
    if let Some(code) = failure { device.state = 13; return code; }
    device.state = 6; 0
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_requestStop(stream: *mut c_void) -> i32 {
    DRIVER.lock().unwrap().devices.get_mut(&(stream as usize)).unwrap().state = 10; 0
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_waitForStateChange(stream: *mut c_void, _: i32, next: *mut i32, _: i64) -> i32 {
    let mut driver = DRIVER.lock().unwrap();
    let disconnect = std::mem::take(&mut driver.wait_disconnect);
    driver.start_transition = false;
    let device = driver.devices.get_mut(&(stream as usize)).unwrap();
    device.state = if disconnect { 13 } else { 4 };
    unsafe { *next = device.state; } if disconnect { -899 } else { 0 }
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudioStream_close(stream: *mut c_void) -> i32 {
    let mut driver = DRIVER.lock().unwrap();
    let device = driver.devices.get_mut(&(stream as usize)).unwrap();
    device.closes += 1;
    assert_eq!(device.closes, 1, "double close");
    if device.state == 13 { -899 } else { 0 }
}
#[unsafe(no_mangle)] unsafe extern "C" fn AAudio_convertResultToText(_: i32) -> *const c_char { c"injected device error".as_ptr() }

#[test]
fn playing_disconnect_preserves_unconsumed_stereo_and_clock() {
    reset(); let mut out = output(2);
    let samples: Vec<i16> = (0..960).collect();
    assert!(out.submit(&samples).unwrap()); out.pause(false).unwrap();
    consume(120); assert_eq!(out.checkpoint_position_frames().unwrap(), 120);
    consume(30); disconnect();
    assert_eq!(out.checkpoint_position_frames().unwrap(), 150);
    assert_eq!(pcm(), samples[300..]); assert!(!out.drained().unwrap());
    consume(330); assert_eq!(out.checkpoint_position_frames().unwrap(), 480);
    assert!(out.drained().unwrap()); out.stop().unwrap(); assert_closed_once();
}
#[test]
fn write_disconnect_accepts_once_and_replays_partial_prefix() {
    reset(); let mut out = output(1);
    DRIVER.lock().unwrap().writes.extend([2, -899]);
    assert!(out.submit(&[1, 2, 3, 4, 5, 6]).unwrap());
    assert_eq!(latest(), 2); assert_eq!(pcm(), [1, 2, 3, 4, 5, 6]);
    out.pause(false).unwrap(); consume(6);
    assert_eq!(out.checkpoint_position_frames().unwrap(), 6); assert!(out.drained().unwrap());
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn paused_disconnect_does_not_start_or_advance() {
    reset(); let mut out = output(1); out.submit(&[1, 2, 3, 4]).unwrap();
    disconnect(); assert_eq!(out.checkpoint_position_frames().unwrap(), 0);
    { let driver = DRIVER.lock().unwrap(); assert_eq!(driver.devices[&driver.next].state, 2); }
    out.pause(false).unwrap(); consume(2); assert_eq!(out.checkpoint_position_frames().unwrap(), 2);
    out.pause(true).unwrap(); disconnect(); out.pause(true).unwrap();
    assert_eq!(out.checkpoint_position_frames().unwrap(), 2); assert_eq!(pcm(), [3, 4]);
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn start_request_disconnect_acknowledges_once() {
    reset(); let mut out = output(1); out.submit(&[1, 2, 3]).unwrap();
    DRIVER.lock().unwrap().start_fail = Some(-899);
    let mut acknowledgements = 0;
    assert!(out.start_with_acknowledgement(&mut || { acknowledgements += 1; true }).unwrap());
    assert_eq!(acknowledgements, 1); assert_eq!(latest(), 2); assert_eq!(pcm(), [1, 2, 3]);
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn disconnect_after_start_ack_does_not_acknowledge_twice() {
    reset(); let mut out = output(1); out.submit(&[1, 2, 3]).unwrap();
    { let mut driver = DRIVER.lock().unwrap(); driver.start_transition = true; driver.wait_disconnect = true; }
    let mut acknowledgements = 0;
    assert!(out.start_with_acknowledgement(&mut || { acknowledgements += 1; true }).unwrap());
    assert_eq!(acknowledgements, 1); assert_eq!(latest(), 2);
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn pause_request_disconnect_recovers_and_stays_paused() {
    reset(); let mut out = output(1); out.submit(&[1, 2, 3]).unwrap(); out.pause(false).unwrap();
    DRIVER.lock().unwrap().pause_fail = Some(-899); out.pause(true).unwrap();
    let driver = DRIVER.lock().unwrap(); assert_eq!(driver.devices[&driver.next].state, 6); drop(driver);
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn repeated_route_changes_keep_a_monotonic_timeline() {
    reset(); let mut out = output(1); out.submit(&(0..100).collect::<Vec<_>>()).unwrap(); out.pause(false).unwrap();
    for count in 1..=5 {
        consume(10); disconnect(); assert_eq!(out.checkpoint_position_frames().unwrap(), count * 10);
        assert_eq!(pcm().first(), Some(&((count * 10) as i16)));
    }
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn backpressure_remains_bounded_after_reconnect() {
    reset(); let mut out = output(1); assert!(out.submit(&vec![1; 9600]).unwrap());
    disconnect(); assert!(!out.submit(&[2]).unwrap()); assert_eq!(pcm().len(), 9600);
    out.pause(false).unwrap(); consume(9600); assert!(out.submit(&[2]).unwrap());
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn persistent_disconnect_has_a_bounded_retry_limit() {
    reset(); let mut out = output(1); DRIVER.lock().unwrap().always_disconnect = true;
    assert!(out.submit(&[1, 2]).is_err()); assert_eq!(latest(), 4);
    out.stop().unwrap(); assert_closed_once();
}
#[test]
fn other_device_errors_are_not_silenced() {
    reset(); let mut out = output(1); DRIVER.lock().unwrap().writes.push_back(-896);
    assert!(out.submit(&[1, 2]).is_err()); assert_eq!(latest(), 1);
    assert!(out.stop().is_err()); assert_closed_once();
}
#[test]
fn stopping_a_disconnected_stream_closes_once_without_reopening() {
    reset(); let mut out = output(1); out.submit(&[1, 2]).unwrap(); out.pause(false).unwrap(); disconnect();
    out.stop().unwrap(); out.stop().unwrap(); drop(out); assert_eq!(latest(), 1); assert_closed_once();
}
