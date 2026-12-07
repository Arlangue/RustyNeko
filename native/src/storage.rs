//! Resolve writable profile directories.
//!
//! Sandboxed and portable launches can run with the OS profile folders marked
//! read-only (for example a restricted runner that only allows writes inside
//! the workspace). In that case the standard `%LOCALAPPDATA%\RustyNeko` and
//! `%APPDATA%\RustyNeko` folders reject every write with "Access is denied".
//! Fall back to a `userdata` folder next to the executable, which is also the
//! existing portable layout, and migrate the profile files once so bookmarks
//! and settings are not lost when the switch happens.

#![cfg_attr(test, allow(dead_code))]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};

static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();
#[cfg(feature = "gui")]
static CONFIG_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Existing portable data folder next to the executable, if any.
pub fn portable_userdata_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("userdata")))
        .filter(|dir| dir.is_dir())
}

/// Root for mutable application data such as bookmarks, notifications and the
/// cover cache.
pub fn data_root() -> PathBuf {
    #[cfg(test)]
    {
        crate::test_support::data_root()
    }
    #[cfg(not(test))]
    {
        DATA_ROOT
            .get_or_init(|| resolve_root(default_data_root()))
            .clone()
    }
}

/// Root for configuration files such as preferences, the theme and AniList
/// credentials.
#[cfg(feature = "gui")]
pub fn config_root() -> PathBuf {
    #[cfg(test)]
    {
        crate::test_support::data_root()
    }
    #[cfg(not(test))]
    {
        CONFIG_ROOT
            .get_or_init(|| resolve_root(default_config_root()))
            .clone()
    }
}

/// Resolves the active bookmarks file path from a stored preference value.
///
/// When profile storage fell back to a portable `userdata` folder because the
/// OS profile directory was read-only, a migrated preference still pointing at
/// the default OS `bookmarks.json` would keep failing on save. Redirect that
/// default path to the active `data_root()` while preserving custom paths.
#[cfg(feature = "gui")]
pub fn resolve_bookmarks_path(configured: &str) -> PathBuf {
    resolve_bookmarks_path_with(configured, &default_data_root(), &data_root())
}

#[cfg(feature = "gui")]
fn resolve_bookmarks_path_with(
    configured: &str,
    default_root: &Path,
    active_root: &Path,
) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return active_root.join("bookmarks.json");
    }
    let candidate = PathBuf::from(trimmed);
    let default_file = default_root.join("bookmarks.json");
    if active_root != default_root && same_path(&candidate, &default_file) {
        return active_root.join("bookmarks.json");
    }
    candidate
}

#[cfg(feature = "gui")]
fn same_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        let normalize = |path: &Path| {
            path.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase()
        };
        normalize(left) == normalize(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn default_data_root() -> PathBuf {
    dirs_next::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RustyNeko")
}

fn default_config_root() -> PathBuf {
    dirs_next::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RustyNeko")
}

fn resolve_root(preferred: PathBuf) -> PathBuf {
    if let Some(userdata) = portable_userdata_dir() {
        return userdata;
    }
    if is_writable_dir(&preferred) {
        return preferred;
    }

    let fallback = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("userdata")));
    if let Some(fallback) = fallback.filter(|dir| is_writable_dir(dir)) {
        migrate_profile_files(&fallback);
        crate::logger::write_stderr(format!(
            "RustyNeko: {} is not writable, using {}",
            preferred.display(),
            fallback.display()
        ));
        return fallback;
    }

    preferred
}

/// Whether `dir` can be created and written to. A failed probe is preferred to
/// waiting for the first bookmark save to fail with an opaque OS error.
fn is_writable_dir(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write-test-{}", std::process::id()));
    let writable = match fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(mut file) => file.write_all(b"ok").is_ok() && file.sync_all().is_ok(),
        Err(_) => false,
    };
    let _ = fs::remove_file(&probe);
    writable
}

const PROFILE_FILES: &[&str] = &[
    "bookmarks.json",
    "preferences.json",
    "theme.json",
    "notifications-state.json",
    "new-chapters.json",
    "pending-chapters.json",
    "last-chapter-check.json",
    "reading-progress.json",
    "discovery.json",
    "discovery-mangadex.json",
    "anilist.json",
    "scheduler.json",
    "settings.json",
    "destinations.json",
    "activity.json",
];

/// Copy the existing profile into the portable fallback. Existing files in the
/// destination win so a failed migration can be retried without clobbering
/// newer data.
fn migrate_profile_files(destination: &Path) {
    migrate_profile_files_from(&[default_data_root(), default_config_root()], destination);
}

fn migrate_profile_files_from(sources: &[PathBuf], destination: &Path) {
    for source in sources {
        for name in PROFILE_FILES {
            let from = source.join(name);
            let to = destination.join(name);
            if to.exists() || !from.is_file() {
                continue;
            }
            if let Ok(bytes) = fs::read(&from) {
                let _ = fs::write(&to, bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_probe_rejects_a_path_that_is_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("blocker");
        fs::write(&file, b"not a directory").unwrap();

        assert!(is_writable_dir(directory.path()));
        assert!(!is_writable_dir(&file));
        assert!(!is_writable_dir(&file.join("nested")));
    }

    #[test]
    fn migration_copies_profile_files_without_overwriting_destination() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(source.join("bookmarks.json"), b"old").unwrap();
        fs::write(source.join("preferences.json"), b"settings").unwrap();
        fs::write(destination.join("bookmarks.json"), b"new").unwrap();

        migrate_profile_files_from(std::slice::from_ref(&source), &destination);

        assert_eq!(
            fs::read(destination.join("bookmarks.json")).unwrap(),
            b"new"
        );
        assert_eq!(
            fs::read(destination.join("preferences.json")).unwrap(),
            b"settings"
        );
    }

    #[cfg(feature = "gui")]
    #[test]
    fn fallback_storage_redirects_default_bookmarks_file_but_keeps_custom_paths() {
        let default_root = Path::new("/readonly/RustyNeko");
        let fallback_root = Path::new("/writable/userdata");
        let default_bookmarks = default_root.join("bookmarks.json");
        let custom_bookmarks = Path::new("/custom/library/bookmarks.json");

        assert_eq!(
            resolve_bookmarks_path_with("", default_root, fallback_root),
            fallback_root.join("bookmarks.json")
        );
        assert_eq!(
            resolve_bookmarks_path_with(
                default_bookmarks.to_str().unwrap(),
                default_root,
                fallback_root,
            ),
            fallback_root.join("bookmarks.json")
        );
        assert_eq!(
            resolve_bookmarks_path_with(
                custom_bookmarks.to_str().unwrap(),
                default_root,
                fallback_root,
            ),
            custom_bookmarks
        );
    }
}
