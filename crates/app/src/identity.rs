//! Which app this build is. The test build ("Rosorah Studio Test", cargo feature `test-build`)
//! installs beside the real app: its own settings folder, window identity and no auto-updates, so
//! trying it never changes the real app's settings or replaces it.
use std::path::PathBuf;

#[cfg(not(feature = "test-build"))]
pub const NAME: &str = "Rosorah Studio";
#[cfg(feature = "test-build")]
pub const NAME: &str = "Rosorah Studio Test";
#[cfg(not(feature = "test-build"))]
pub const APP_ID: &str = "io.rosorah.Studio";
#[cfg(feature = "test-build")]
pub const APP_ID: &str = "io.rosorah.StudioTest";
const FOLDER: &str = if cfg!(feature = "test-build") { "rosorah-studio-test" } else { "rosorah-studio" };
/// Whether this build updates itself from the releases page.
pub const UPDATES: bool = !cfg!(feature = "test-build");

/// This app's settings folder: ~/.config/rosorah-studio, %APPDATA%\rosorah-studio.
pub fn config_dir() -> PathBuf {
    auroracast_core::platform::config_root().join(FOLDER)
}

/// The folder holding the app's own files (browser, browser runtime, fonts, plugins): the program's
/// folder. On Windows the test build sits in a `test` folder inside Rosorah Studio's and uses its files.
pub fn install_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let dir = exe.parent().map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    if cfg!(all(feature = "test-build", windows))
        && !dir.join("browser").is_dir()
        && let Some(main) = dir.parent().filter(|p| p.join("browser").is_dir())
    {
        return main.to_path_buf();
    }
    dir
}

/// The test build starts from a copy of the real app's settings (scenes, streaming setup, themes),
/// made once, so it opens on the same scenes. After that the two are separate.
#[cfg(feature = "test-build")]
pub fn seed_from_main() {
    let root = auroracast_core::platform::config_root();
    let (main, test) = (root.join("rosorah-studio"), config_dir());
    if test.exists() || !main.is_dir() {
        return;
    }
    if let Err(e) = copy_tree(&main, &test) {
        eprintln!("Couldn't copy Rosorah Studio's settings for the test build: {e}");
    }
}
#[cfg(feature = "test-build")]
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        // Logs and the browser runtime belong to the install they came from.
        if matches!(name.to_str(), Some("logs" | "browser-runtime")) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}
#[cfg(not(feature = "test-build"))]
pub fn seed_from_main() {}
