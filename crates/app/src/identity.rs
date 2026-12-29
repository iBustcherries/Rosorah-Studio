//! Which app this is: its name, window identity, settings folder and install folder.
use std::path::PathBuf;

pub const NAME: &str = "Rosorah Studio";
pub const APP_ID: &str = "io.rosorah.Studio";

/// This app's settings folder: ~/.config/rosorah-studio, %APPDATA%\rosorah-studio.
pub fn config_dir() -> PathBuf {
    auroracast_core::platform::config_root().join("rosorah-studio")
}

/// The folder holding the app's own files (browser, browser runtime, fonts, plugins): the program's.
pub fn install_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent().map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
}
