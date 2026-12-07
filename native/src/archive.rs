//! CBZ archive writer for downloaded chapter pages.
//!
//! Files are inserted in filename order, so zero-padded page names such as
//! `001.png` and `002.webp` remain in the intended reading order.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

/// A filesystem-safe name for manga and chapter directories. Keep readable
/// titles while preventing separators, reserved Windows names and traversal.
pub fn safe_path_component(value: &str, fallback: &str) -> String {
    let mut name = value
        .trim()
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                character
            }
        })
        .take(120)
        .collect::<String>();
    name = name.trim().trim_end_matches(['.', ' ']).to_owned();
    if name.is_empty() {
        name = fallback.to_owned();
    }
    let reserved = ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
        || (1..=9).any(|index| {
            name.eq_ignore_ascii_case(&format!("COM{index}"))
                || name.eq_ignore_ascii_case(&format!("LPT{index}"))
        });
    if reserved {
        name.insert(0, '_');
    }
    name
}

fn naming_template_slot() -> &'static RwLock<Option<String>> {
    static SLOT: OnceLock<RwLock<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Set the download naming template. Empty values and the historical
/// `{series}/{chapter}` default keep the existing layout untouched.
///
/// Supported placeholders: `{series}`, `{chapter}`, `{number}`, `{provider}`
/// and `{group}`. A template without a path separator (for example
/// `Chapitre {number}`) only renames the chapter folder/archive.
pub fn set_naming_template(template: impl Into<String>) {
    let template = template.into();
    let trimmed = template.trim();
    let value =
        (!trimmed.is_empty() && trimmed != "{series}/{chapter}").then(|| trimmed.to_owned());
    if let Ok(mut slot) = naming_template_slot().write() {
        *slot = value;
    }
}

fn naming_template() -> Option<String> {
    naming_template_slot()
        .read()
        .ok()
        .and_then(|slot| slot.as_ref().cloned())
}

fn chapter_segment(series_title: &str, chapter_title: &str, chapter_id: &str) -> String {
    match naming_template() {
        Some(template) => {
            let relative =
                format_chapter_relative_path(&template, series_title, chapter_title, "", None);
            relative
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| safe_path_component(chapter_title, chapter_id))
        }
        None => safe_path_component(chapter_title, chapter_id),
    }
}

/// Extract the first integer (optionally decimal) run from a chapter title:
/// `"Chapter 12.5 - Bonus"` becomes `"12.5"`.
pub fn extract_chapter_number(title: &str) -> Option<String> {
    let bytes = title.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index + 1 < bytes.len() && bytes[index] == b'.' && bytes[index + 1].is_ascii_digit()
            {
                index += 1;
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
            }
            let raw = &title[start..index];
            let trimmed = raw.trim_start_matches('0');
            let normalized = if trimmed.is_empty() || trimmed.starts_with('.') {
                format!("0{trimmed}")
            } else {
                trimmed.to_owned()
            };
            return Some(normalized);
        }
        index += 1;
    }
    None
}

fn resolve_template_path(
    output_root: &Path,
    series_title: &str,
    series_directory: &Path,
    relative: &Path,
) -> PathBuf {
    let mut segments = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect::<Vec<_>>();
    if segments
        .first()
        .is_some_and(|first| normalized_title(first) == normalized_title(series_title))
    {
        segments.remove(0);
        let mut path = series_directory.to_path_buf();
        for segment in segments {
            path.push(segment);
        }
        path
    } else {
        let mut path = output_root.to_path_buf();
        for segment in segments {
            path.push(segment);
        }
        path
    }
}

/// Store a chapter inside its manga directory, with images beside the CBZ.
pub fn chapter_output_directory(
    output_root: &Path,
    series_title: &str,
    chapter_title: &str,
    chapter_id: &str,
) -> PathBuf {
    let series_directory = find_child_by_title(output_root, series_title, true)
        .unwrap_or_else(|| output_root.join(safe_path_component(series_title, "Manga")));
    if let Some(template) = naming_template() {
        if template.contains(['/', '\\']) {
            let relative =
                format_chapter_relative_path(&template, series_title, chapter_title, "", None);
            return resolve_template_path(output_root, series_title, &series_directory, &relative);
        }
    }
    series_directory.join(chapter_segment(series_title, chapter_title, chapter_id))
}

/// Append `.cbz` to the whole chapter folder name rather than replacing a
/// possible dotted chapter number such as `Chapter 1.5`.
pub fn chapter_archive_path(chapter_directory: &Path) -> PathBuf {
    let Some(name) = chapter_directory.file_name() else {
        return chapter_directory.with_extension("cbz");
    };
    let mut archive_name = name.to_os_string();
    archive_name.push(".cbz");
    chapter_directory.with_file_name(archive_name)
}

/// Pre-scanned index of downloaded chapters for one series inside `output_root`,
/// avoiding repeated directory listings and ZIP opens over SMB/UNC shares.
#[cfg(any(feature = "gui", test))]
pub struct SeriesDownloadIndex {
    output_root: PathBuf,
    provider_id: String,
    series_id: String,
    series_directory: Option<PathBuf>,
    root_entries: std::collections::HashSet<std::ffi::OsString>,
    mangadex_entries: std::collections::HashSet<std::ffi::OsString>,
    subdir_names: std::collections::HashSet<std::ffi::OsString>,
    subdirs: Vec<(String, PathBuf)>,
    subdirs_by_bucket: std::collections::HashMap<String, Vec<usize>>,
    cbzs: Vec<IndexedCbz>,
    cbz_by_name: std::collections::HashMap<std::ffi::OsString, usize>,
    cbz_by_bucket: std::collections::HashMap<String, Vec<usize>>,
}

#[cfg(any(feature = "gui", test))]
struct IndexedCbz {
    path: PathBuf,
    normalized_stem: String,
    in_progress: bool,
    matched_by_stem: bool,
    has_pages: Option<bool>,
    comic_title: Option<Option<String>>,
}

#[cfg(any(feature = "gui", test))]
fn title_bucket_key(normalized: &str) -> String {
    let mut digits = String::new();
    for ch in normalized.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    if digits.is_empty() {
        normalized.to_owned()
    } else {
        digits
    }
}

#[cfg(any(feature = "gui", test))]
impl SeriesDownloadIndex {
    pub fn new(output_root: &Path, provider_id: &str, series_id: &str, series_title: &str) -> Self {
        let mut root_entries = std::collections::HashSet::new();
        let wanted_series = normalized_title(series_title);
        let mut series_directory = None;
        if let Ok(entries) = fs::read_dir(output_root) {
            for entry in entries.filter_map(Result::ok) {
                let name = entry.file_name();
                root_entries.insert(name.clone());
                if series_directory.is_none() && !wanted_series.is_empty() {
                    let path = entry.path();
                    if path.is_dir()
                        && name
                            .to_str()
                            .is_some_and(|raw| normalized_title(raw) == wanted_series)
                    {
                        series_directory = Some(path);
                    }
                }
            }
        }

        let mut mangadex_entries = std::collections::HashSet::new();
        if provider_id == "mangadex" {
            let mangadex_dir = output_root.join("mangadex").join(series_id);
            if let Ok(entries) = fs::read_dir(mangadex_dir) {
                for entry in entries.filter_map(Result::ok) {
                    mangadex_entries.insert(entry.file_name());
                }
            }
        }

        let mut subdir_names = std::collections::HashSet::new();
        let mut subdirs = Vec::new();
        let mut subdirs_by_bucket: std::collections::HashMap<String, Vec<usize>> =
            std::collections::HashMap::new();
        let mut cbzs = Vec::new();
        let mut cbz_by_name = std::collections::HashMap::new();
        let mut cbz_by_bucket: std::collections::HashMap<String, Vec<usize>> =
            std::collections::HashMap::new();
        if let Some(dir) = series_directory.as_deref() {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.filter_map(Result::ok) {
                    let path = entry.path();
                    if path.is_dir() {
                        if let Some(os_name) = path.file_name() {
                            subdir_names.insert(os_name.to_os_string());
                            if let Some(name) = os_name.to_str() {
                                let norm = normalized_title(name);
                                let bucket = title_bucket_key(&norm);
                                let idx = subdirs.len();
                                subdirs.push((norm, path));
                                subdirs_by_bucket.entry(bucket).or_default().push(idx);
                            }
                        }
                    } else if is_cbz_file(&path) {
                        let file_name = entry.file_name();
                        let normalized_stem = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(normalized_title)
                            .unwrap_or_default();
                        let bucket = title_bucket_key(&normalized_stem);
                        let idx = cbzs.len();
                        cbz_by_name.insert(file_name, idx);
                        cbz_by_bucket.entry(bucket).or_default().push(idx);
                        cbzs.push(IndexedCbz {
                            path,
                            normalized_stem,
                            in_progress: false,
                            matched_by_stem: false,
                            has_pages: None,
                            comic_title: None,
                        });
                    }
                }
            }
        }
        for cbz in &mut cbzs {
            if let Some(stem) = cbz.path.file_stem() {
                if subdir_names.contains(stem) {
                    cbz.in_progress = cbz.path.with_extension("").join(".in-progress").exists();
                }
            }
        }
        Self {
            output_root: output_root.to_owned(),
            provider_id: provider_id.to_owned(),
            series_id: series_id.to_owned(),
            series_directory,
            root_entries,
            mangadex_entries,
            subdir_names,
            subdirs,
            subdirs_by_bucket,
            cbzs,
            cbz_by_name,
            cbz_by_bucket,
        }
    }

    pub fn has_chapter(&mut self, chapter_title: &str, chapter_id: &str) -> bool {
        let series_title = self
            .series_directory
            .as_deref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let mut chapter_names = vec![safe_path_component(chapter_title, chapter_id)];
        let templated = chapter_segment(&series_title, chapter_title, chapter_id);
        if !chapter_names.contains(&templated) {
            chapter_names.push(templated);
        }
        for chapter_name in &chapter_names {
            let chapter_os = std::ffi::OsString::from(chapter_name);
            let mut cbz_os = chapter_os.clone();
            cbz_os.push(".cbz");
            if self.series_directory.is_some() && self.subdir_names.contains(&chapter_os) {
                let current = self.series_directory.as_deref().unwrap().join(chapter_name);
                if directory_has_pages_or_completion(&current) {
                    return true;
                }
            }
            if let Some(&idx) = self.cbz_by_name.get(&cbz_os) {
                let cbz = &mut self.cbzs[idx];
                if !cbz.in_progress {
                    cbz.matched_by_stem = true;
                    if *cbz
                        .has_pages
                        .get_or_insert_with(|| fast_cbz_has_pages(&cbz.path))
                    {
                        return true;
                    }
                }
            }
        }
        let old_flat_os = std::ffi::OsString::from(chapter_id);
        if self.root_entries.contains(&old_flat_os) {
            let old_flat = self.output_root.join(chapter_id);
            if directory_has_pages_or_completion(&old_flat) {
                return true;
            }
        }
        if self.provider_id == "mangadex" && self.mangadex_entries.contains(&old_flat_os) {
            let old_mangadex = self
                .output_root
                .join("mangadex")
                .join(&self.series_id)
                .join(chapter_id);
            if directory_has_pages_or_completion(&old_mangadex) {
                return true;
            }
        }
        let mut wanted_titles = vec![normalized_title(chapter_title)];
        for chapter_name in &chapter_names {
            let wanted = normalized_title(chapter_name);
            if !wanted.is_empty() && !wanted_titles.contains(&wanted) {
                wanted_titles.push(wanted);
            }
        }
        for wanted in &wanted_titles {
            if wanted.is_empty() {
                continue;
            }
            let bucket = title_bucket_key(wanted);
            if let Some(indices) = self.subdirs_by_bucket.get(&bucket) {
                for &idx in indices {
                    let (name, path) = &self.subdirs[idx];
                    if normalized_titles_match(name, wanted)
                        && directory_has_pages_or_completion(path)
                    {
                        return true;
                    }
                }
            }
            if let Some(indices) = self.cbz_by_bucket.get(&bucket) {
                for &idx in indices {
                    let cbz = &mut self.cbzs[idx];
                    if cbz.in_progress || !normalized_titles_match(&cbz.normalized_stem, wanted) {
                        continue;
                    }
                    cbz.matched_by_stem = true;
                    if *cbz
                        .has_pages
                        .get_or_insert_with(|| fast_cbz_has_pages(&cbz.path))
                    {
                        return true;
                    }
                }
            }
        }
        if self.cbzs.len() <= 20 {
            let wanted_titles = chapter_names
                .iter()
                .map(|name| normalized_title(name))
                .collect::<Vec<_>>();
            for cbz in &mut self.cbzs {
                if cbz.in_progress || cbz.matched_by_stem {
                    continue;
                }
                let title_matches = cbz
                    .comic_title
                    .get_or_insert_with(|| comic_info_title(&cbz.path))
                    .as_deref()
                    .is_some_and(|title| {
                        let normalized = normalized_title(title);
                        wanted_titles
                            .iter()
                            .any(|wanted| normalized_titles_match(&normalized, wanted))
                    });
                if title_matches
                    && *cbz
                        .has_pages
                        .get_or_insert_with(|| fast_cbz_has_pages(&cbz.path))
                {
                    return true;
                }
            }
        }
        false
    }
}

/// Detect new RustyNeko downloads, older flat ID-based layouts, and HakuNeko
/// style archives such as `mangas/GALAXIAS/Chapter 1.cbz`.
pub fn has_downloaded_chapter(
    output_root: &Path,
    provider_id: &str,
    series_id: &str,
    series_title: &str,
    chapter_title: &str,
    chapter_id: &str,
) -> bool {
    let current = chapter_output_directory(output_root, series_title, chapter_title, chapter_id);
    if directory_has_pages_or_completion(&current) {
        return true;
    }

    if legacy_locations_have_chapter(output_root, provider_id, series_id, &current, chapter_id) {
        return true;
    }

    let Some(series_directory) = find_child_by_title(output_root, series_title, true) else {
        return false;
    };
    if let Some(chapter_directory) = find_child_by_title(&series_directory, chapter_title, true) {
        if directory_has_pages_or_completion(&chapter_directory) {
            return true;
        }
    }

    let wanted = normalized_title(chapter_title);
    if wanted.is_empty() {
        return false;
    }
    fs::read_dir(series_directory)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .any(|path| {
            if !is_cbz_file(&path) {
                return false;
            }
            let filename_matches = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| normalized_titles_match(&normalized_title(stem), &wanted));
            let title_matches = filename_matches
                || comic_info_title(&path).is_some_and(|title| {
                    normalized_titles_match(&normalized_title(&title), &wanted)
                });
            let chapter_folder = path.with_extension("");
            title_matches && !chapter_folder.join(".in-progress").exists() && cbz_has_pages(&path)
        })
}

/// Resolve the local file or folder that can be opened in the reader, using
/// the same layouts as [`has_downloaded_chapter`].
#[cfg(feature = "gui")]
pub fn find_downloaded_chapter(
    output_root: &Path,
    provider_id: &str,
    series_id: &str,
    series_title: &str,
    chapter_title: &str,
    chapter_id: &str,
) -> Option<PathBuf> {
    let current = chapter_output_directory(output_root, series_title, chapter_title, chapter_id);
    if let Some(path) = downloaded_chapter_path(&current) {
        return Some(path);
    }

    let old_flat = output_root.join(chapter_id);
    if old_flat != current {
        if let Some(path) = downloaded_chapter_path(&old_flat) {
            return Some(path);
        }
    }
    if provider_id == "mangadex" {
        let old_mangadex = output_root
            .join("mangadex")
            .join(series_id)
            .join(chapter_id);
        if let Some(path) = downloaded_chapter_path(&old_mangadex) {
            return Some(path);
        }
    }

    let series_directory = find_child_by_title(output_root, series_title, true)?;
    if let Some(chapter_directory) = find_child_by_title(&series_directory, chapter_title, true) {
        if let Some(path) = downloaded_chapter_path(&chapter_directory) {
            return Some(path);
        }
    }

    let mut wanted_titles = vec![normalized_title(chapter_title)];
    let templated = normalized_title(&chapter_segment(series_title, chapter_title, chapter_id));
    if !templated.is_empty() && !wanted_titles.contains(&templated) {
        wanted_titles.push(templated);
    }
    wanted_titles.retain(|title| !title.is_empty());
    if wanted_titles.is_empty() {
        return None;
    }

    for entry in fs::read_dir(&series_directory).ok()?.flatten() {
        let path = entry.path();
        if !is_cbz_file(&path) {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(normalized_title)
            .unwrap_or_default();
        let comic_title = comic_info_title(&path).map(|title| normalized_title(&title));
        let matches = wanted_titles.iter().any(|wanted| {
            normalized_titles_match(&stem, wanted)
                || comic_title
                    .as_deref()
                    .is_some_and(|title| normalized_titles_match(title, wanted))
        });
        if matches && !path.with_extension("").join(".in-progress").exists() && cbz_has_pages(&path)
        {
            return Some(path);
        }
    }
    None
}

#[cfg(feature = "gui")]
fn downloaded_chapter_path(directory: &Path) -> Option<PathBuf> {
    if directory.join(".in-progress").exists() {
        return None;
    }
    let archive = chapter_archive_path(directory);
    if archive.is_file() {
        return Some(archive);
    }
    if directory.join(".complete").is_file() {
        return Some(directory.to_path_buf());
    }
    if fs::read_dir(directory)
        .ok()?
        .flatten()
        .any(|entry| entry.path().is_file() && is_image(&entry.path()))
    {
        return Some(directory.to_path_buf());
    }
    None
}

fn is_cbz_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("cbz"))
}

fn legacy_locations_have_chapter(
    output_root: &Path,
    provider_id: &str,
    series_id: &str,
    current: &Path,
    chapter_id: &str,
) -> bool {
    let old_flat = output_root.join(chapter_id);
    if old_flat != current && directory_has_pages_or_completion(&old_flat) {
        return true;
    }
    if provider_id == "mangadex" {
        let old_mangadex = output_root
            .join("mangadex")
            .join(series_id)
            .join(chapter_id);
        if directory_has_pages_or_completion(&old_mangadex) {
            return true;
        }
    }
    false
}

fn directory_has_pages_or_completion(directory: &Path) -> bool {
    if directory.join(".in-progress").exists() {
        return false;
    }
    if directory.join(".complete").is_file() || cbz_has_pages(&chapter_archive_path(directory)) {
        return true;
    }
    fs::read_dir(directory)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| entry.path().is_file() && is_image(&entry.path()))
}

pub(crate) fn find_child_by_title(
    parent: &Path,
    title: &str,
    directories_only: bool,
) -> Option<PathBuf> {
    let wanted = normalized_title(title);
    if wanted.is_empty() {
        return None;
    }
    fs::read_dir(parent)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            (!directories_only || path.is_dir())
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| normalized_title(name) == wanted)
        })
}

fn normalized_title(value: &str) -> String {
    let raw: String = value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|character| character.is_alphanumeric() || *character == '.')
        .collect();
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let trimmed = chars[start..i]
                .iter()
                .collect::<String>()
                .trim_start_matches('0')
                .to_owned();
            if trimmed.is_empty() {
                out.push('0');
            } else {
                out.push_str(&trimmed);
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn normalized_titles_match(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    if !short.ends_with(|ch: char| ch.is_ascii_digit()) {
        return false;
    }
    let Some(suffix) = long.strip_prefix(short) else {
        return false;
    };
    // Allow "Chapter 57" to match "Chapter 57: Friends Forever" while keeping
    // "Chapter 57.5", "Chapter 570", and "Chapter 57 Part 1" distinct.
    suffix.starts_with(|ch: char| ch.is_alphabetic())
        && !suffix.starts_with("part")
        && !suffix.starts_with("pt")
        && !suffix.starts_with("half")
}

/// Keep the pages outside the library and publish the archive only after verification.
pub fn publish_cbz(
    pages: &Path,
    target: &Path,
    create: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .context("CBZ has no destination folder")?;
    fs::create_dir_all(parent)?;
    let temporary = tempfile::Builder::new()
        .prefix(".rustyneko-")
        .suffix(".part")
        .tempfile_in(parent)?;
    create(temporary.path())?;
    validate_generated_pages(pages, temporary.path())?;
    temporary.persist(target)?;
    Ok(())
}

/// Remove generated pages only after the completed archive can be opened.
pub fn retain_cbz_only(directory: &Path) -> Result<()> {
    let pages = validate_generated_pages(directory, &chapter_archive_path(directory))?;
    for page in pages {
        fs::remove_file(page)?;
    }
    for marker in [".complete", ".in-progress", ".mangadex.json"] {
        match fs::remove_file(directory.join(marker)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if fs::read_dir(directory)?.next().is_none() {
        fs::remove_dir(directory)?;
    }
    Ok(())
}

fn validate_generated_pages(directory: &Path, archive: &Path) -> Result<Vec<PathBuf>> {
    let mut cbz = ZipArchive::new(File::open(archive)?)?;
    let mut pages = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if entry.file_type()?.is_file()
            && is_image(&path)
            && path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.bytes().all(|byte| byte.is_ascii_digit()))
        {
            let mut archived = cbz.by_name(name)?;
            anyhow::ensure!(
                archived.size() > 0 && archived.size() == entry.metadata()?.len(),
                "Invalid archived page: {name}"
            );
            // Pages are written with `CompressionMethod::Stored`: their size is
            // authoritative and the data was already copied host-side. Only
            // compressed entries need a full read to validate the stream, which
            // saves a complete archive read per downloaded chapter.
            if archived.compression() != CompressionMethod::Stored {
                std::io::copy(&mut archived, &mut std::io::sink())?;
            }
            pages.push(path);
        }
    }
    anyhow::ensure!(!pages.is_empty(), "No generated pages found in the CBZ");
    Ok(pages)
}

#[cfg(any(feature = "gui", test))]
fn fast_cbz_has_pages(path: &Path) -> bool {
    // Real CBZ archives (>= 1 KiB) are accepted without opening the ZIP over SMB;
    // smaller files (including unit-test fixtures) still verify image entries.
    if fs::metadata(path).is_ok_and(|meta| meta.len() >= 1024) {
        return true;
    }
    cbz_has_pages(path)
}

fn cbz_has_pages(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return false;
    };
    (0..archive.len()).any(|index| {
        archive
            .by_index(index)
            .ok()
            .is_some_and(|entry| is_image(Path::new(entry.name())))
    })
}

fn comic_info_title(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let entry = archive.by_name("ComicInfo.xml").ok()?;
    let mut xml = String::new();
    entry.take(256 * 1024).read_to_string(&mut xml).ok()?;
    let start = xml.find("<Title>")? + "<Title>".len();
    let end = start + xml[start..].find("</Title>")?;
    Some(
        xml[start..end]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ComicMetadata<'a> {
    pub volume: Option<&'a str>,
    pub number: Option<&'a str>,
    pub translator: Option<&'a str>,
    pub language: Option<&'a str>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputFormat {
    Folder,
    #[default]
    Cbz,
    Pdf,
}

#[allow(dead_code)]
pub fn format_chapter_relative_path(
    template: &str,
    series: &str,
    chapter: &str,
    provider: &str,
    group: Option<&str>,
) -> PathBuf {
    let raw = if template.trim().is_empty() {
        "{series}/{chapter}"
    } else {
        template.trim()
    };
    let group_val = group.filter(|g| !g.trim().is_empty()).unwrap_or("Unknown");
    let number = extract_chapter_number(chapter).unwrap_or_else(|| chapter.to_owned());
    let mut out = PathBuf::new();
    for segment in raw.split(['/', '\\']) {
        let trimmed = segment.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            continue;
        }
        let replaced = trimmed
            .replace("{series}", series)
            .replace("{chapter}", chapter)
            .replace("{number}", &number)
            .replace("{provider}", provider)
            .replace("{group}", group_val);
        out.push(safe_path_component(&replaced, "item"));
    }
    if out.as_os_str().is_empty() {
        out.push(safe_path_component(series, "series"));
        out.push(safe_path_component(chapter, "chapter"));
    }
    out
}

/// Create a PDF 1.4 from the image files in `source_dir`, encoding each page
/// as a JPEG XObject (`/DCTDecode`).
#[allow(dead_code)]
pub fn create_pdf_from_dir(source_dir: &Path, output_file: &Path) -> Result<()> {
    let mut files = fs::read_dir(source_dir)
        .with_context(|| format!("read chapter image directory {}", source_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file() && is_image(path) && is_pdf_capable(path))
        .collect::<Vec<_>>();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    anyhow::ensure!(!files.is_empty(), "no image files to put in PDF");

    if let Some(parent) = output_file.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }

    struct PdfPage {
        width: u32,
        height: u32,
        jpeg: Vec<u8>,
    }
    let mut pages = Vec::with_capacity(files.len());
    for path in files {
        let raw = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let img = crate::media::decode_image_bytes(&raw)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("decode image {}", path.display()))?;
        let rgb = img.to_rgb8();
        let (width, height) = rgb.dimensions();
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
        encoder
            .encode(rgb.as_raw(), width, height, image::ExtendedColorType::Rgb8)
            .with_context(|| format!("encode JPEG for {}", path.display()))?;
        pages.push(PdfPage {
            width,
            height,
            jpeg,
        });
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets: Vec<usize> = Vec::new();
    let page_count = pages.len();
    offsets.push(out.len());
    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    offsets.push(out.len());
    let kids: Vec<String> = (0..page_count)
        .map(|i| format!("{} 0 R", 3 + i * 3))
        .collect();
    out.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
            kids.join(" "),
            page_count
        )
        .as_bytes(),
    );

    for (i, page) in pages.iter().enumerate() {
        let page_id = 3 + i * 3;
        let content_id = 4 + i * 3;
        let image_id = 5 + i * 3;

        offsets.push(out.len());
        out.extend_from_slice(
            format!(
                "{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Resources << /XObject << /Im0 {image_id} 0 R >> >> /Contents {content_id} 0 R >>\nendobj\n",
                page.width, page.height
            )
            .as_bytes(),
        );

        let stream = format!("q {} 0 0 {} 0 0 cm /Im0 Do Q", page.width, page.height);
        offsets.push(out.len());
        out.extend_from_slice(
            format!(
                "{content_id} 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
                stream.len(),
                stream
            )
            .as_bytes(),
        );

        offsets.push(out.len());
        out.extend_from_slice(
            format!(
                "{image_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
                page.width,
                page.height,
                page.jpeg.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&page.jpeg);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    let xref_offset = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
    );
    for offset in &offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            offsets.len() + 1,
            xref_offset
        )
        .as_bytes(),
    );

    let mut file = File::create(output_file)
        .with_context(|| format!("create PDF {}", output_file.display()))?;
    file.write_all(&out)
        .with_context(|| format!("write PDF {}", output_file.display()))?;
    Ok(())
}

/// Create a CBZ from the image files in `source_dir`.
///
/// Only common image formats are included. Names (including their original
/// extensions) are kept in the archive and sorted lexicographically.
pub fn create_cbz_from_dir(
    source_dir: &Path,
    output_file: &Path,
    series_title: &str,
    chapter_title: &str,
) -> Result<()> {
    create_cbz_from_dir_with_metadata(source_dir, output_file, series_title, chapter_title, None)
}

pub fn create_cbz_from_dir_with_metadata(
    source_dir: &Path,
    output_file: &Path,
    series_title: &str,
    chapter_title: &str,
    extra: Option<&ComicMetadata<'_>>,
) -> Result<()> {
    let mut files = fs::read_dir(source_dir)
        .with_context(|| format!("read chapter image directory {}", source_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file() && is_image(path))
        .collect::<Vec<_>>();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    anyhow::ensure!(!files.is_empty(), "no image files to put in CBZ");

    if let Some(parent) = output_file.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let output = File::create(output_file)
        .with_context(|| format!("create CBZ {}", output_file.display()))?;
    let mut archive = ZipWriter::new(output);
    // Manga images are already compressed (JPEG/PNG/WebP); storing them avoids
    // spending CPU on deflate for little or no size reduction.
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o644);

    for path in files {
        let name = path
            .file_name()
            .context("image has no filename")?
            .to_string_lossy();
        archive.start_file(name.as_ref(), options)?;
        let mut image =
            File::open(&path).with_context(|| format!("open image {}", path.display()))?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = image.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            archive.write_all(&buffer[..count])?;
        }
    }
    let metadata = comic_info_xml(series_title, chapter_title, extra);
    archive.start_file("ComicInfo.xml", options)?;
    archive.write_all(metadata.as_bytes())?;
    archive.finish()?;
    Ok(())
}

fn comic_info_xml(
    series_title: &str,
    chapter_title: &str,
    extra: Option<&ComicMetadata<'_>>,
) -> String {
    fn escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }
    fn optional_tag(name: &str, value: Option<&str>) -> String {
        value
            .filter(|value| !value.trim().is_empty())
            .map(|value| format!("\n  <{name}>{}</{name}>", escape(value)))
            .unwrap_or_default()
    }

    let extra = extra.copied().unwrap_or_default();
    let notes = extra
        .language
        .filter(|lang| !lang.trim().is_empty())
        .map(|lang| format!("Translated language: {lang}"));
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ComicInfo>\n  <Series>{}</Series>\n  <Title>{}</Title>\n  <Manga>YesAndRightToLeft</Manga>{}{}{}{}\n</ComicInfo>\n",
        escape(series_title),
        escape(chapter_title),
        optional_tag("Volume", extra.volume),
        optional_tag("Number", extra.number),
        optional_tag("Translator", extra.translator),
        optional_tag("Notes", notes.as_deref()),
    )
}

pub(crate) fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(crate::media::is_image_extension)
}

/// PDF export embeds a decoded JPEG per page, so only formats this build can
/// decode qualify. AVIF is a valid page for browsers and CBZ readers but has no
/// decoder here; skipping it keeps the rest of the chapter exportable.
fn is_pdf_capable(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(crate::media::is_decodable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture_archive(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = File::create(path).unwrap();
        let mut archive = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        archive.start_file("001.jpg", options).unwrap();
        archive.write_all(b"fixture image bytes").unwrap();
        archive.start_file("ComicInfo.xml", options).unwrap();
        archive
            .write_all(b"<ComicInfo><Title>Chapter 1</Title><Series>GALAXIAS</Series></ComicInfo>")
            .unwrap();
        archive.finish().unwrap();
    }

    #[test]
    fn extracts_the_chapter_number_from_a_title() {
        assert_eq!(
            extract_chapter_number("Chapter 12.5 - Bonus").as_deref(),
            Some("12.5")
        );
        assert_eq!(extract_chapter_number("Chapitre 007").as_deref(), Some("7"));
        assert_eq!(
            extract_chapter_number("Chapitre 0.5").as_deref(),
            Some("0.5")
        );
        assert_eq!(extract_chapter_number("Bonus"), None);
    }

    #[test]
    fn recognizes_named_manga_folder_and_cbz_chapter() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("rustyneko-archive-{nonce}"));
        fixture_archive(&root.join("GALAXIAS").join("Chapter 1.cbz"));

        assert!(has_downloaded_chapter(
            &root,
            "weebcentral",
            "series-id",
            "Galaxias",
            "Chapter 1",
            "chapter-id",
        ));
        assert!(!has_downloaded_chapter(
            &root,
            "weebcentral",
            "series-id",
            "Galaxias",
            "Chapter 2",
            "chapter-id-2",
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publishes_cbz_without_a_chapter_folder_or_partial_archive() {
        let pages = tempfile::tempdir().unwrap();
        let library = tempfile::tempdir().unwrap();
        let chapter = library.path().join("Manga/Chapter 1");
        let archive = chapter_archive_path(&chapter);
        fs::write(pages.path().join("001.jpg"), b"fixture page").unwrap();
        assert!(publish_cbz(pages.path(), &archive, |_| Ok(())).is_err());
        assert!(!archive.exists());
        publish_cbz(pages.path(), &archive, |target| {
            assert!(!chapter.exists());
            assert!(!archive.exists());
            create_cbz_from_dir(pages.path(), target, "Manga", "Chapter 1")
        })
        .unwrap();
        assert!(cbz_has_pages(&archive));
        assert_eq!(fs::read_dir(archive.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn keeps_generated_images_until_the_cbz_is_verified() {
        let root = std::env::temp_dir().join(format!(
            "rustyneko-cbz-cleanup-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let chapter = root.join("Chapter 1.5");
        fs::create_dir_all(&chapter).unwrap();
        let image = chapter.join("001.jpg");
        fs::write(&image, b"example page").unwrap();
        assert!(retain_cbz_only(&chapter).is_err());
        assert!(image.is_file());
        let target = chapter_archive_path(&chapter);
        create_cbz_from_dir(&chapter, &target, "Example", "Chapter 1.5").unwrap();
        retain_cbz_only(&chapter).unwrap();
        assert!(!chapter.exists());
        assert!(cbz_has_pages(&target));
        #[cfg(feature = "gui")]
        {
            let mut reader = crate::reader::ReaderState::open("example", &target).unwrap();
            assert_eq!(
                reader.archive_page().unwrap().unwrap().1.as_ref(),
                b"example page"
            );
        }
        fs::remove_file(target).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn keeps_decimal_chapters_distinct_and_inside_the_series_folder() {
        let root = PathBuf::from("mangas");
        let directory = chapter_output_directory(&root, "Manga: Title", "Chapter 1.5", "id");
        assert_eq!(
            directory.parent(),
            Some(root.join("Manga_ Title").as_path())
        );
        assert_eq!(
            chapter_archive_path(&directory).file_name().unwrap(),
            "Chapter 1.5.cbz"
        );
        assert_ne!(
            normalized_title("Chapter 1.5"),
            normalized_title("Chapter 15")
        );
        assert!(!Path::new(&safe_path_component("../Manga", "Manga")).is_absolute());
    }

    #[test]
    fn recognizes_hakuneko_cbz_files_in_a_named_manga_folder() {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("native crate has a workspace parent")
            .to_path_buf();
        let downloads = workspace.join("mangas");
        let series_directory = downloads.join("GALAXIAS");
        if !series_directory.join("Chapter 1.cbz").is_file() {
            return;
        }

        for chapter in 1..=35 {
            let title = format!("Chapter {chapter}");
            assert!(
                has_downloaded_chapter(
                    &downloads,
                    "weebcentral",
                    "01J76XYHG2EQ1BDMECZRFSKAY6",
                    "Galaxias",
                    &title,
                    &format!("test-id-{chapter}"),
                ),
                "{} should be recognized from the provided GALAXIAS CBZ folder",
                title
            );
        }
    }

    #[test]
    fn recognizes_subtitled_cbz_chapters_and_series_index_without_false_matches() {
        let root = tempfile::tempdir().unwrap();
        let series_dir = root.path().join("After God");
        fixture_archive(&series_dir.join("Chapter 1.cbz"));
        let subtitled = series_dir.join("Chapter 57 Friends Forever.cbz");
        fs::create_dir_all(&series_dir).unwrap();
        {
            let file = File::create(&subtitled).unwrap();
            let mut archive = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            archive.start_file("001.jpg", options).unwrap();
            archive.write_all(b"page").unwrap();
            archive.start_file("ComicInfo.xml", options).unwrap();
            archive
                .write_all(
                    b"<ComicInfo><Title>Chapter 57: Friends Forever</Title><Series>After God</Series></ComicInfo>",
                )
                .unwrap();
            archive.finish().unwrap();
        }
        fixture_archive(&series_dir.join("Chapter 58.cbz"));
        fs::create_dir_all(series_dir.join("Chapter 58")).unwrap();
        fs::write(series_dir.join("Chapter 58/.in-progress"), b"1").unwrap();

        let mut index = SeriesDownloadIndex::new(root.path(), "weebcentral", "s1", "After God");
        assert!(index.has_chapter("Chapter 1", "c1"));
        assert!(index.has_chapter("Chapter 57", "c57"));
        assert!(index.has_chapter("Chapter 57: Friends Forever", "c57"));
        assert!(!index.has_chapter("Chapter 5", "c5"));
        assert!(!index.has_chapter("Chapter 57.5", "c57-5"));
        assert!(!index.has_chapter("Chapter 570", "c570"));
        assert!(!index.has_chapter("Chapter 57 Part 1", "c57p1"));
        assert!(!index.has_chapter("Chapter 58", "c58"));

        assert!(has_downloaded_chapter(
            root.path(),
            "weebcentral",
            "s1",
            "After God",
            "Chapter 57",
            "c57",
        ));
        assert!(!has_downloaded_chapter(
            root.path(),
            "weebcentral",
            "s1",
            "After God",
            "Chapter 57.5",
            "c57-5",
        ));
    }

    #[test]
    fn pdf_export_skips_pages_this_build_cannot_decode() {
        let dir = tempfile::tempdir().unwrap();
        image::RgbImage::from_pixel(4, 4, image::Rgb([0, 255, 0]))
            .save(dir.path().join("001.png"))
            .unwrap();
        // AVIF is a valid page for browsers, but this build has no decoder.
        std::fs::write(dir.path().join("002.avif"), b"not decodable").unwrap();
        let pdf_path = dir.path().join("chapter.pdf");
        create_pdf_from_dir(dir.path(), &pdf_path).unwrap();
        let bytes = std::fs::read(&pdf_path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(text.matches("/Subtype /Image").count(), 1);
    }

    #[test]
    fn creates_valid_pdf_from_images_and_formats_templates() {
        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([255, 0, 0]));
        img.save(dir.path().join("001.png")).unwrap();
        let pdf_path = dir.path().join("chapter.pdf");
        create_pdf_from_dir(dir.path(), &pdf_path).unwrap();
        let bytes = std::fs::read(&pdf_path).unwrap();
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert!(bytes.ends_with(b"%%EOF\n"));

        let rel = format_chapter_relative_path(
            "{provider}/{series}/{chapter} [{group}]",
            "GALAXIAS",
            "Chapter 1",
            "MangaDex",
            Some("Alpha"),
        );
        assert_eq!(
            rel,
            PathBuf::from("MangaDex")
                .join("GALAXIAS")
                .join("Chapter 1 [Alpha]")
        );
    }
}
