//! Windows platform adapter. Simulation and services live in cs2-player-core.
pub use cs2_player_core::*;
use anyhow::{Context, Result, bail};
use cs2_runtime::{InputEvent, InputKey};
use cs2_renderer::Point;
use std::path::{Path, PathBuf};
use std::sync::Arc;
mod window_host;
pub use window_host::{DesktopWindowState, WindowHost, run_windowed, select_game_directory, select_media_file};
#[cfg(windows)]
pub use window_host::WinitWindowHost;
#[cfg(windows)]
mod window_media;
#[cfg(windows)]
mod window_renderer;
#[cfg(all(windows, not(feature = "gpu")))]
mod window_pixels;
mod input_history_native;
#[cfg(windows)]
mod fes_window_windows;
#[cfg(windows)]
mod settings_menu_windows;
#[cfg(all(windows, feature = "gpu-raster"))]
mod gpu_raster {
    pub use cs2_player_core::{HostWindowsDevice as WindowsPresentationDevice, HostWindowsSurface as WindowsSurface};
    pub fn report(message: &str) { eprintln!("CS2 GPU {message}"); }
}
