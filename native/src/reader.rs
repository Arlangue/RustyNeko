//! Minimal manga reading state: ordered local pages, navigation and persisted
//! chapter progress. The UI can render `current_image_uri()` with `egui::Image`.

use crate::locale::text;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{HashMap, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FitMode {
    /// Fit the whole page inside the reader viewport.
    #[default]
    Contain,
    /// Use the available width and preserve the page aspect ratio.
    Width,
    /// Fit the page height inside the reader viewport.
    Height,
    /// Display the image at its native pixel size.
    Original,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadingMode {
    #[default]
    SinglePage,
    DoublePage,
    Webtoon,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadingDirection {
    #[default]
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReaderState {
    pub chapter_id: String,
    pub pages: Vec<PathBuf>,
    pub current_page: usize,
    pub fit_mode: FitMode,
    #[serde(default)]
    pub reading_mode: ReadingMode,
    #[serde(default)]
    pub direction: ReadingDirection,
    #[serde(default = "default_zoom")]
    pub zoom: f32,
    #[serde(default)]
    pub double_page_cover_offset: bool,
    #[serde(default = "default_webtoon_gap")]
    pub webtoon_gap_px: f32,
    archive: Option<PathBuf>,
    #[serde(skip)]
    cached_pages: HashMap<usize, Arc<[u8]>>,
    #[serde(skip)]
    cached_order: VecDeque<usize>,
    #[serde(skip)]
    cached_bytes: usize,
}

/// Keep decoded page files in memory up to this budget. A whole chapter usually
/// fits, so webtoon mode reads each page from the archive once instead of
/// re-reading it on every frame.
const MAX_CACHED_PAGE_BYTES: usize = 96 * 1024 * 1024;

fn default_zoom() -> f32 {
    1.0
}

fn default_webtoon_gap() -> f32 {
    8.0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterProgress {
    /// Zero-based index of the last page opened.
    pub page: usize,
    pub total_pages: usize,
}

impl ReaderState {
    /// Scan a downloaded chapter directory or CBZ archive. Pages are sorted
    /// in natural numeric order so `2.jpg` precedes `10.jpg`.
    pub fn open(chapter_id: impl Into<String>, directory: &Path) -> std::io::Result<Self> {
        let archive = directory.is_file().then(|| directory.to_owned());
        let mut pages = if archive.is_some() {
            let zip =
                zip::ZipArchive::new(fs::File::open(directory)?).map_err(std::io::Error::other)?;
            zip.file_names()
                .filter_map(|name| name.ok())
                .map(|name| PathBuf::from(name.as_ref()))
                .filter(|path| is_image(path))
                .collect::<Vec<_>>()
        } else {
            fs::read_dir(directory)?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.is_file() && is_image(path))
                .collect()
        };
        pages.sort_by(|left, right| compare_paths_natural(left, right));
        Ok(Self {
            chapter_id: chapter_id.into(),
            pages,
            current_page: 0,
            fit_mode: FitMode::Contain,
            reading_mode: ReadingMode::SinglePage,
            direction: ReadingDirection::LeftToRight,
            zoom: 1.0,
            double_page_cover_offset: false,
            webtoon_gap_px: 8.0,
            archive,
            cached_pages: HashMap::new(),
            cached_order: VecDeque::new(),
            cached_bytes: 0,
        })
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Human-readable chapter label for the reader toolbar. The internal
    /// `chapter_id` may be a provider/progress key, so prefer the file or
    /// folder name when available.
    pub fn display_name(&self) -> String {
        if let Some(archive) = &self.archive {
            if let Some(name) = archive.file_stem().and_then(|name| name.to_str()) {
                return name.to_owned();
            }
        }
        if let Some(parent) = self.pages.first().and_then(|page| page.parent()) {
            if let Some(name) = parent.file_name().and_then(|name| name.to_str()) {
                return name.to_owned();
            }
        }
        self.chapter_id.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    #[allow(dead_code)]
    pub fn current_image(&self) -> Option<&Path> {
        self.pages.get(self.current_page).map(PathBuf::as_path)
    }

    pub fn image_uri_at(&self, index: usize) -> Option<String> {
        self.pages
            .get(index)
            .and_then(|path| Url::from_file_path(path).ok())
            .map(|url| url.to_string())
    }

    /// File URI suitable for `egui::Image::from_uri`, when egui's file loader
    /// is enabled by the application.
    #[allow(dead_code)]
    pub fn current_image_uri(&self) -> Option<String> {
        self.image_uri_at(self.current_page)
    }

    #[allow(dead_code)]
    pub fn archive_page(&mut self) -> std::io::Result<Option<(String, Arc<[u8]>)>> {
        self.archive_page_at(self.current_page)
    }

    pub fn archive_page_at(
        &mut self,
        index: usize,
    ) -> std::io::Result<Option<(String, Arc<[u8]>)>> {
        let page = self.pages.get(index).ok_or(std::io::ErrorKind::NotFound)?;
        let extension = page
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let needs_transcode = crate::media::page_needs_transcode(page);
        if !needs_transcode && !crate::media::is_decodable(&extension) {
            return Err(std::io::Error::other(format!(
                "{} (.{extension})",
                text(
                    "Format d’image non pris en charge",
                    "Unsupported image format"
                )
            )));
        }
        // Directory pages are normally streamed straight from disk by the
        // image loader. Pages in a format the loader cannot decode have to be
        // read and converted here instead.
        if self.archive.is_none() && !needs_transcode {
            return Ok(None);
        }
        let name = page.to_string_lossy();
        let uri = match &self.archive {
            Some(archive) => format!("bytes://{}/{}", archive.display(), name),
            None => format!("bytes://{}", page.display()),
        };
        if let Some(bytes) = self.cached_pages.get(&index) {
            return Ok(Some((uri, bytes.clone())));
        }
        let mut bytes = Vec::new();
        const MAX_PAGE_BYTES: u64 = 64 * 1024 * 1024;
        if let Some(archive) = &self.archive {
            let mut zip =
                zip::ZipArchive::new(fs::File::open(archive)?).map_err(std::io::Error::other)?;
            let entry = zip.by_name(&name).map_err(std::io::Error::other)?;
            entry.take(MAX_PAGE_BYTES + 1).read_to_end(&mut bytes)?;
        } else {
            bytes = fs::read(page)?;
        }
        if bytes.len() as u64 > MAX_PAGE_BYTES {
            return Err(std::io::Error::other(text(
                "Page trop volumineuse",
                "Page exceeds the size limit",
            )));
        }
        if needs_transcode {
            let (transcoded, _) = crate::media::transcode_page(&bytes).map_err(|error| {
                std::io::Error::other(format!(
                    "{}: {error}",
                    text("Conversion de page impossible", "Could not convert page")
                ))
            })?;
            bytes = transcoded;
        }
        let bytes: Arc<[u8]> = bytes.into();
        self.cache_page(index, bytes.clone());
        Ok(Some((uri, bytes)))
    }

    fn cache_page(&mut self, index: usize, bytes: Arc<[u8]>) {
        if let Some(previous) = self.cached_pages.insert(index, bytes.clone()) {
            self.cached_bytes = self.cached_bytes.saturating_sub(previous.len());
        } else {
            self.cached_order.push_back(index);
        }
        self.cached_bytes = self.cached_bytes.saturating_add(bytes.len());
        // Evict oldest pages only when the budget is exceeded, instead of
        // dropping the whole cache (which forced a full re-read per frame in
        // webtoon mode).
        while self.cached_bytes > MAX_CACHED_PAGE_BYTES && self.cached_order.len() > 1 {
            let Some(oldest) = self.cached_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.cached_pages.remove(&oldest) {
                self.cached_bytes = self.cached_bytes.saturating_sub(removed.len());
            }
        }
    }

    /// Returns the ordered page indices currently visible in SinglePage or DoublePage mode.
    pub fn visible_page_indices(&self) -> Vec<usize> {
        if self.pages.is_empty() {
            return Vec::new();
        }
        let cur = self.current_page.min(self.pages.len() - 1);
        match self.reading_mode {
            ReadingMode::SinglePage => vec![cur],
            ReadingMode::DoublePage => {
                if self.double_page_cover_offset && cur == 0 {
                    return vec![0];
                }
                let start = if self.double_page_cover_offset {
                    if cur % 2 == 1 {
                        cur
                    } else {
                        cur.saturating_sub(1)
                    }
                } else {
                    cur - (cur % 2)
                };
                let mut indices = vec![start];
                if start + 1 < self.pages.len() {
                    indices.push(start + 1);
                }
                if self.direction == ReadingDirection::RightToLeft {
                    indices.reverse();
                }
                indices
            }
            ReadingMode::Webtoon => (0..self.pages.len()).collect(),
        }
    }

    pub fn step_forward(&mut self) -> bool {
        if self.pages.is_empty() {
            return false;
        }
        match self.reading_mode {
            ReadingMode::DoublePage => {
                let step = if self.double_page_cover_offset && self.current_page == 0 {
                    1
                } else {
                    if self.current_page + 2 >= self.pages.len() {
                        return false;
                    }
                    2
                };
                let target = (self.current_page + step).min(self.pages.len() - 1);
                if target != self.current_page {
                    self.current_page = target;
                    true
                } else {
                    false
                }
            }
            _ => self.next_page(),
        }
    }

    pub fn step_backward(&mut self) -> bool {
        if self.current_page == 0 || self.pages.is_empty() {
            return false;
        }
        match self.reading_mode {
            ReadingMode::DoublePage => {
                let target = if self.double_page_cover_offset && self.current_page <= 1 {
                    0
                } else {
                    self.current_page.saturating_sub(2)
                };
                if target != self.current_page {
                    self.current_page = target;
                    true
                } else {
                    false
                }
            }
            _ => self.previous_page(),
        }
    }

    pub fn next_page(&mut self) -> bool {
        if self.current_page + 1 < self.pages.len() {
            self.current_page += 1;
            true
        } else {
            false
        }
    }

    pub fn previous_page(&mut self) -> bool {
        if self.current_page > 0 {
            self.current_page -= 1;
            true
        } else {
            false
        }
    }

    pub fn go_to_page(&mut self, page: usize) -> bool {
        if page < self.pages.len() {
            self.current_page = page;
            true
        } else {
            false
        }
    }

    pub fn progress(&self) -> ChapterProgress {
        ChapterProgress {
            page: self.current_page,
            total_pages: self.pages.len(),
        }
    }
}

/// A small JSON store keyed by chapter ID. The parent app can place this file
/// alongside its other user data and persist after each navigation action.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProgressStore {
    chapters: HashMap<String, ChapterProgress>,
    #[serde(default)]
    read_overrides: HashMap<String, bool>,
}

impl ProgressStore {
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, chapter_id: &str) -> Option<ChapterProgress> {
        self.chapters.get(chapter_id).copied()
    }

    pub fn is_read(&self, chapter_id: &str) -> bool {
        self.read_overrides
            .get(chapter_id)
            .copied()
            .unwrap_or_else(|| {
                self.chapters.get(chapter_id).is_some_and(|progress| {
                    progress.total_pages > 0
                        && progress.page.saturating_add(1) >= progress.total_pages
                })
            })
    }

    pub fn set_read(&mut self, chapter_id: impl Into<String>, read: bool) {
        self.read_overrides.insert(chapter_id.into(), read);
    }

    pub fn update(&mut self, chapter_id: impl Into<String>, progress: ChapterProgress) {
        let chapter_id = chapter_id.into();
        if progress.total_pages > 0 && progress.page.saturating_add(1) >= progress.total_pages {
            self.read_overrides.remove(&chapter_id);
        }
        self.chapters.insert(chapter_id, progress);
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::theme::write_config_file(path, &bytes)
    }
}

fn compare_paths_natural(left: &Path, right: &Path) -> Ordering {
    let mut left_components = left.components();
    let mut right_components = right.components();
    loop {
        match (left_components.next(), right_components.next()) {
            (Some(a), Some(b)) => {
                let ord = natural_cmp(
                    &a.as_os_str().to_string_lossy(),
                    &b.as_os_str().to_string_lossy(),
                );
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

pub(crate) fn natural_cmp(left: &str, right: &str) -> Ordering {
    let mut a = left.as_bytes();
    let mut b = right.as_bytes();
    while !a.is_empty() && !b.is_empty() {
        let a_digit = a[0].is_ascii_digit();
        let b_digit = b[0].is_ascii_digit();
        if a_digit && b_digit {
            let a_len = a.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let b_len = b.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let (a_num, a_rest) = a.split_at(a_len);
            let (b_num, b_rest) = b.split_at(b_len);

            let a_trimmed = trim_leading_zeros(a_num);
            let b_trimmed = trim_leading_zeros(b_num);
            let ord = a_trimmed
                .len()
                .cmp(&b_trimmed.len())
                .then_with(|| a_trimmed.cmp(b_trimmed))
                .then_with(|| a_num.len().cmp(&b_num.len()));
            if ord != Ordering::Equal {
                return ord;
            }
            a = a_rest;
            b = b_rest;
        } else {
            let a_len = a.iter().take_while(|byte| !byte.is_ascii_digit()).count();
            let b_len = b.iter().take_while(|byte| !byte.is_ascii_digit()).count();
            let (a_txt, a_rest) = a.split_at(a_len);
            let (b_txt, b_rest) = b.split_at(b_len);
            let ord = a_txt
                .to_ascii_lowercase()
                .cmp(&b_txt.to_ascii_lowercase())
                .then_with(|| a_txt.cmp(b_txt));
            if ord != Ordering::Equal {
                return ord;
            }
            a = a_rest;
            b = b_rest;
        }
    }
    a.len().cmp(&b.len())
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let first_nonzero = digits
        .iter()
        .position(|byte| *byte != b'0')
        .unwrap_or(digits.len());
    &digits[first_nonzero..]
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(crate::media::is_image_extension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    #[test]
    fn opens_cbz_and_decodes_a_page_from_the_embedded_reader() {
        let directory = tempfile::tempdir().unwrap();
        let archive_path = directory.path().join("Chapter 1.cbz");
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([12, 34, 56])))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();

        let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
        archive
            .start_file("001.png", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(png.get_ref()).unwrap();
        archive.finish().unwrap();

        let mut reader = ReaderState::open("series/chapter-1", &archive_path).unwrap();
        assert_eq!(reader.page_count(), 1);
        let (_, bytes) = reader.archive_page().unwrap().unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1, 1));
    }

    #[test]
    fn manual_read_state_persists_and_completed_reading_clears_an_unread_override() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reading-progress.json");
        let mut store = ProgressStore::default();

        store.update(
            "series/chapter-1",
            ChapterProgress {
                page: 0,
                total_pages: 10,
            },
        );
        assert!(!store.is_read("series/chapter-1"));
        store.set_read("series/chapter-1", true);
        assert!(store.is_read("series/chapter-1"));
        store.save(&path).unwrap();
        let mut restored = ProgressStore::load(&path);
        assert!(restored.is_read("series/chapter-1"));

        restored.set_read("series/chapter-1", false);
        assert!(!restored.is_read("series/chapter-1"));
        restored.update(
            "series/chapter-1",
            ChapterProgress {
                page: 9,
                total_pages: 10,
            },
        );
        assert!(restored.is_read("series/chapter-1"));
    }

    #[test]
    fn natural_sorting_orders_unpadded_pages_and_subdirectories() {
        let directory = tempfile::tempdir().unwrap();
        let archive_path = directory.path().join("Chapter 1.cbz");
        let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for name in [
            "10.jpg",
            "2.jpg",
            "1.jpg",
            "page_20.png",
            "page_3.png",
            "ch10/1.jpg",
            "ch2/1.jpg",
            "ch2/10.jpg",
            "ch2/2.jpg",
        ] {
            archive.start_file(name, options).unwrap();
            archive.write_all(b"img").unwrap();
        }
        archive.finish().unwrap();

        let reader = ReaderState::open("series/chapter-1", &archive_path).unwrap();
        let ordered: Vec<String> = reader
            .pages
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(
            ordered,
            vec![
                "1.jpg",
                "2.jpg",
                "10.jpg",
                "ch2/1.jpg",
                "ch2/2.jpg",
                "ch2/10.jpg",
                "ch10/1.jpg",
                "page_3.png",
                "page_20.png",
            ]
        );
    }

    #[test]
    fn double_page_mode_handles_rtl_and_cover_offset() {
        let mut reader = ReaderState {
            chapter_id: "test/1".into(),
            pages: (1..=5).map(|i| PathBuf::from(format!("{i}.jpg"))).collect(),
            current_page: 0,
            fit_mode: FitMode::Contain,
            reading_mode: ReadingMode::DoublePage,
            direction: ReadingDirection::RightToLeft,
            zoom: 1.0,
            double_page_cover_offset: true,
            webtoon_gap_px: 8.0,
            archive: None,
            cached_pages: HashMap::new(),
            cached_order: VecDeque::new(),
            cached_bytes: 0,
        };
        assert_eq!(reader.visible_page_indices(), vec![0]);
        assert!(reader.step_forward());
        assert_eq!(reader.current_page, 1);
        assert_eq!(reader.visible_page_indices(), vec![2, 1]);
        assert!(reader.step_forward());
        assert_eq!(reader.current_page, 3);
        assert_eq!(reader.visible_page_indices(), vec![4, 3]);
        assert!(!reader.step_forward());
        assert!(reader.step_backward());
        assert_eq!(reader.current_page, 1);
        assert!(reader.step_backward());
        assert_eq!(reader.current_page, 0);
        assert!(!reader.step_backward());
    }
}
