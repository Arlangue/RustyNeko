//! Helpers shared by unit tests, compiled only for test builds.

use std::path::PathBuf;

/// Isolated data folder for the current test process.
///
/// Unit tests construct the real `App`, which persists bookmarks, notification
/// state and preferences while it is being built. Without this redirect, a test
/// could overwrite the favorites of whoever runs the suite.
pub(crate) fn data_root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("rustyneko-tests-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
    .clone()
}
