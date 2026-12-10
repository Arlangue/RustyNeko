use crate::connector;
use crate::locale::{localized_format, set_language, text, Language};
use crate::mangadex;
use crate::mangadot;
use crate::mangapill;
use crate::provider::{decode_saved_series, Provider};
use crate::reader::{
    natural_cmp, FitMode, ProgressStore, ReaderState, ReadingDirection, ReadingMode,
};
use crate::theme::{ThemeChoice, ThemeColors, ThemeConfig};
use eframe::egui::{self, Align, Color32, RichText, Stroke, Vec2};
use reqwest::{header, Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const BASE: &str = "https://weebcentral.com";
const DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DISCOVERY_CARD_LIMIT: usize = 20;
const SETTINGS_SCROLL_MULTIPLIER: f32 = 3.0;
const CAROUSEL_SCROLL_MULTIPLIER: f32 = 2.0;
const CAROUSEL_CLIP_MARGIN: f32 = 0.0;
const SEARCH_PROVIDERS: [Provider; 4] = [
    Provider::WeebCentral,
    Provider::MangaDex,
    Provider::MangaPill,
    Provider::MangaDot,
];
#[cfg(test)]
const FAVORITE_SCAN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
#[cfg(test)]
const INITIAL_FAVORITE_SCAN_DELAY: Duration = Duration::from_secs(30);

#[cfg(test)]
fn remaining_favorite_scan_delay(last_scan_at: Option<SystemTime>, now: SystemTime) -> Duration {
    let Some(last_scan_at) = last_scan_at else {
        return INITIAL_FAVORITE_SCAN_DELAY;
    };
    match now.duration_since(last_scan_at) {
        Ok(age) => FAVORITE_SCAN_INTERVAL.saturating_sub(age),
        Err(_) => FAVORITE_SCAN_INTERVAL,
    }
}

fn remaining_discovery_cache_ttl(fetched_at: Option<SystemTime>, now: SystemTime) -> Duration {
    fetched_at
        .and_then(|fetched_at| now.duration_since(fetched_at).ok())
        .map(|age| DISCOVERY_CACHE_TTL.saturating_sub(age))
        .unwrap_or_default()
}

fn scan_succeeded(error_count: usize) -> bool {
    error_count == 0
}

fn background_poll_needed(
    busy: bool,
    search_in_progress: bool,
    chapter_request_pending: bool,
    scan_pending: usize,
    download_active: bool,
) -> bool {
    busy || search_in_progress || chapter_request_pending || scan_pending > 0 || download_active
}

fn next_ui_repaint_delay(now: Instant, next_scan: Instant, background_work: bool) -> Duration {
    if background_work {
        Duration::from_millis(120)
    } else {
        next_scan.saturating_duration_since(now)
    }
}

fn parse_discovery_response(body: &str, page_url: &Url) -> Result<Vec<Series>, String> {
    let mangas =
        connector::parse_homepage_results(body, page_url).map_err(|error| error.to_string())?;
    Ok(mangas
        .into_iter()
        .map(|manga| Series {
            title: manga.title,
            url: manga.url,
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: manga.cover_url,
            latest_id: String::new(),
        })
        .collect())
}

fn mangadex_series(manga: mangadex::MangaResult) -> Series {
    Series {
        title: manga.title,
        url: format!("https://mangadex.org/title/{}", manga.id),
        latest: String::new(),
        provider: Provider::MangaDex,
        cover_url: None,
        latest_id: String::new(),
    }
}

fn search_job(id: u64, provider: Provider, query: &str) -> Result<Job, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err(text("Saisis un titre à rechercher", "Enter a title to search").into());
    }
    Ok(Job::Search {
        id,
        provider,
        query: query.to_owned(),
    })
}

#[derive(Clone, Serialize, Deserialize)]
struct Series {
    title: String,
    url: String,
    latest: String,
    #[serde(default)]
    provider: Provider,
    #[serde(default)]
    cover_url: Option<String>,
    #[serde(default)]
    latest_id: String,
}
#[derive(Clone)]
struct Chapter {
    publication_date: Option<chrono::NaiveDate>,
    title: String,
    url: String,
    downloaded: bool,
    provider: Provider,
    scanlation_group_id: Option<String>,
    scanlation_group_name: Option<String>,
}

fn parse_chapter_date(value: &str) -> Option<chrono::NaiveDate> {
    let value = value.trim();
    chrono::DateTime::parse_from_rfc3339(value)
        // MangaDot returns PostgreSQL timestamps with a short UTC offset.
        .or_else(|_| chrono::DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f%#z"))
        .map(|timestamp| timestamp.date_naive())
        .ok()
}
const CHAPTER_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CHAPTER_CACHE_CAPACITY: usize = 64;
/// Number of releases kept in `new-chapters.json` after they have been read or
/// downloaded. Pending notifications live in `pending-chapters.json`.
const NOTIFICATION_HISTORY_LIMIT: usize = 20;
const CHAPTER_ACTION_BUTTON_SIZE: [f32; 2] = [108.0, 30.0];

struct CachedChapters {
    loaded_at: Instant,
    chapters: Vec<Chapter>,
}

impl CachedChapters {
    fn is_fresh(&self) -> bool {
        self.loaded_at.elapsed() < CHAPTER_CACHE_TTL
    }
}

struct DownloadEntry {
    url: String,
    title: String,
    state: DownloadState,
    pages: Option<(usize, usize)>,
    job: Option<DownloadJobMeta>,
}

#[derive(Clone)]
struct DownloadJobMeta {
    provider: Provider,
    series_url: String,
    series_title: String,
    chapter_title: String,
    scanlation_group_id: Option<String>,
    scanlation_group_name: Option<String>,
}

impl DownloadEntry {
    fn completed_in(&self, chapter_url: &str, directory: &Path) -> bool {
        self.url == chapter_url
            && matches!(&self.state, DownloadState::Complete(path)
                if path.starts_with(directory) && path.exists())
    }
}

enum DownloadState {
    Queued,
    Running,
    Complete(PathBuf),
    Failed(String),
}

impl DownloadState {
    fn active(&self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

enum Message {
    DownloadStarted(String),
    DownloadCancelled(String),
    DownloadProgress(String, usize, usize),
    DownloadFailed(String, String),
    Search(u64, Result<Vec<Series>, String>),
    Discovery(DiscoverySource, Result<Vec<Series>, String>),
    Chapters {
        series_url: String,
        output_directory: PathBuf,
        scan: bool,
        chapters: Vec<Chapter>,
    },
    ScanFailed(String, String),
    Downloaded {
        path: String,
        chapter_url: String,
    },
    LocalChapters(PathBuf, Vec<LocalChapter>),
    CoverProgress(usize, usize),
    CoversRefreshed {
        updated: usize,
        skipped: usize,
        errors: usize,
        paths: Vec<(String, String)>,
    },
    MetadataProgress(usize, usize),
    MetadataWritten {
        written: usize,
        unmatched: usize,
        errors: usize,
    },
    EmbedProgress(usize, usize),
    MetadataEmbedded {
        embedded: usize,
        unchanged: usize,
        errors: usize,
        unmatched: usize,
    },
    Error(Option<String>, String),
}

#[derive(Clone)]
struct NotifySender {
    tx: Sender<Message>,
    ctx: Option<egui::Context>,
}

impl NotifySender {
    fn send(&self, msg: Message) -> Result<(), mpsc::SendError<Message>> {
        let result = self.tx.send(msg);
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
        result
    }
}
enum Job {
    Search {
        id: u64,
        provider: Provider,
        query: String,
    },
    Discover(DiscoverySource),
    Chapters {
        provider: Provider,
        series_url: String,
        series_title: String,
    },
    Check {
        provider: Provider,
        series_url: String,
        series_title: String,
    },
    Download {
        provider: Provider,
        url: String,
        series_url: String,
        series_title: String,
        chapter_title: String,
        scanlation_group_id: Option<String>,
        scanlation_group_name: Option<String>,
    },
    RefreshCovers {
        targets: Vec<(Series, PathBuf)>,
    },
    WriteMetadata {
        targets: Vec<(String, PathBuf)>,
        token: String,
    },
    EmbedMetadata {
        targets: Vec<(String, PathBuf)>,
        token: String,
    },
}

impl Job {
    fn provider(&self) -> Provider {
        match self {
            Self::Search { provider, .. }
            | Self::Chapters { provider, .. }
            | Self::Check { provider, .. }
            | Self::Download { provider, .. } => *provider,
            Self::Discover(source) => source.provider(),
            Self::RefreshCovers { .. } => Provider::WeebCentral,
            Self::WriteMetadata { .. } => Provider::WeebCentral,
            Self::EmbedMetadata { .. } => Provider::WeebCentral,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DiscoverySource {
    WeebCentral,
    MangaDex,
}

impl DiscoverySource {
    fn provider(self) -> Provider {
        match self {
            Self::WeebCentral => Provider::WeebCentral,
            Self::MangaDex => Provider::MangaDex,
        }
    }

    fn cache_path(self) -> PathBuf {
        data_path().with_file_name(match self {
            Self::WeebCentral => "discovery.json",
            Self::MangaDex => "discovery-mangadex.json",
        })
    }
}
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    language: Language,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_delay_ms: Option<u64>,
    export_cbz: bool,
    download_directory: String,
    connector_delays: Option<ConnectorDelays>,
    bookmarks_file: String,
    #[serde(default)]
    series_directories: HashMap<String, String>,
    auto_scan_enabled: bool,
    auto_download: bool,
    auto_scan_interval_minutes: u64,
    desktop_notifications: bool,
    log_enabled: bool,
    reader_fit_mode: FitMode,
    reader_mode: ReadingMode,
    reader_direction: ReadingDirection,
    #[serde(default = "default_reader_zoom")]
    reader_zoom: f32,
    reader_cover_offset: bool,
    #[serde(default = "default_reader_webtoon_gap")]
    reader_webtoon_gap: f32,
    #[serde(default = "default_mangadex_language")]
    mangadex_language: String,
    #[serde(default)]
    http_proxy: String,
    #[serde(default)]
    custom_user_agent: String,
    #[serde(default)]
    setup_completed: bool,
    #[serde(default)]
    output_format: Option<crate::archive::OutputFormat>,
    #[serde(default = "default_naming_template")]
    naming_template: String,
    #[serde(default)]
    post_download_command: String,
}

fn default_naming_template() -> String {
    "{series}/{chapter}".to_owned()
}

fn default_mangadex_language() -> String {
    "en".to_owned()
}

fn default_reader_zoom() -> f32 {
    1.0
}

fn default_reader_webtoon_gap() -> f32 {
    8.0
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: Language::default(),
            request_delay_ms: None,
            export_cbz: true,
            download_directory: String::new(),
            connector_delays: None,
            bookmarks_file: String::new(),
            series_directories: HashMap::new(),
            auto_scan_enabled: true,
            auto_download: false,
            auto_scan_interval_minutes: 60,
            desktop_notifications: true,
            log_enabled: false,
            reader_fit_mode: FitMode::Contain,
            reader_mode: ReadingMode::SinglePage,
            reader_direction: ReadingDirection::LeftToRight,
            reader_zoom: 1.0,
            reader_cover_offset: false,
            reader_webtoon_gap: 8.0,
            mangadex_language: default_mangadex_language(),
            http_proxy: String::new(),
            custom_user_agent: String::new(),
            setup_completed: false,
            output_format: None,
            naming_template: default_naming_template(),
            post_download_command: String::new(),
        }
    }
}

impl Preferences {
    fn effective_connector_delays(&self) -> ConnectorDelays {
        self.connector_delays
            .or_else(|| self.request_delay_ms.map(ConnectorDelays::from_legacy))
            .unwrap_or_default()
    }
}

fn resolve_series_output_directory(
    base: &Path,
    series_directories: &HashMap<String, String>,
    series_url: Option<&str>,
) -> PathBuf {
    series_url
        .and_then(|url| series_directories.get(url))
        .and_then(|raw| normalize_directory_input(raw))
        .unwrap_or_else(|| base.to_path_buf())
}

fn default_mangadex_page_ms() -> u64 {
    500
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct ConnectorDelays {
    weebcentral_ms: u64,
    mangadex_ms: u64,
    #[serde(default = "default_mangadex_page_ms")]
    mangadex_page_ms: u64,
    mangapill_ms: u64,
    mangadot_ms: u64,
}

impl Default for ConnectorDelays {
    fn default() -> Self {
        Self {
            weebcentral_ms: Provider::WeebCentral.default_request_delay_ms(),
            mangadex_ms: Provider::MangaDex.default_request_delay_ms(),
            mangadex_page_ms: default_mangadex_page_ms(),
            mangapill_ms: Provider::MangaPill.default_request_delay_ms(),
            mangadot_ms: Provider::MangaDot.default_request_delay_ms(),
        }
    }
}

impl ConnectorDelays {
    fn for_provider(self, provider: Provider) -> u64 {
        match provider {
            Provider::WeebCentral => self.weebcentral_ms,
            Provider::MangaDex => self.mangadex_ms.max(1600),
            Provider::MangaPill => self.mangapill_ms.max(900),
            Provider::MangaDot => self.mangadot_ms.max(900),
        }
    }

    fn from_legacy(request_delay_ms: u64) -> Self {
        Self {
            weebcentral_ms: request_delay_ms,
            mangadex_ms: request_delay_ms.max(1600),
            mangadex_page_ms: default_mangadex_page_ms(),
            mangapill_ms: request_delay_ms.max(900),
            mangadot_ms: request_delay_ms.max(900),
        }
    }
}

pub fn launch() -> eframe::Result<()> {
    launch_with_initial_cbz(None)
}

pub fn launch_reader(path: PathBuf) -> eframe::Result<()> {
    launch_with_initial_cbz(Some(path))
}

/// Logo shown in the window title bar, task switcher and desktop entry.
fn window_icon() -> egui::IconData {
    match image::load_from_memory(include_bytes!("../assets/rustyneko-icon-256.png")) {
        Ok(image) => {
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            egui::IconData {
                rgba: rgba.into_raw(),
                width,
                height,
            }
        }
        Err(_) => egui::IconData {
            rgba: vec![0, 0, 0, 0],
            width: 1,
            height: 1,
        },
    }
}

fn run_with_renderer(
    renderer: eframe::Renderer,
    initial_cbz: Option<PathBuf>,
) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        centered: true,
        renderer,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([760.0, 500.0])
            .with_icon(window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "RustyNeko",
        options,
        Box::new(move |cc| {
            style(&cc.egui_ctx);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut app = App::new_with_context(Some(cc.egui_ctx.clone()));
            app.theme_config.apply(&cc.egui_ctx);
            if let Some(path) = initial_cbz.clone() {
                let id = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("cbz")
                    .to_owned();
                app.open_reader(id, path);
            }
            Ok(Box::new(app))
        }),
    )
}

fn launch_with_initial_cbz(initial_cbz: Option<PathBuf>) -> eframe::Result<()> {
    use eframe::Renderer::{Glow, Wgpu};

    let renderer = std::env::var("RUSTYNEKO_RENDERER").unwrap_or_default();
    if renderer.eq_ignore_ascii_case("glow") {
        return run_with_renderer(Glow, initial_cbz);
    }

    // WGPU probes several graphics backends on Windows, which loads extra driver code.
    let (primary, fallback) =
        if cfg!(target_os = "windows") && !renderer.eq_ignore_ascii_case("wgpu") {
            (Glow, Wgpu)
        } else {
            (Wgpu, Glow)
        };
    match run_with_renderer(primary, initial_cbz.clone()) {
        Ok(()) => Ok(()),
        Err(error) => {
            crate::logger::error(format!(
                "{primary:?} renderer failed ({error}), falling back to {fallback:?}"
            ));
            run_with_renderer(fallback, initial_cbz)
        }
    }
}

fn app_version_label() -> &'static str {
    static LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LABEL.get_or_init(|| {
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let built_at = std::env::current_exe()
            .ok()
            .and_then(|path| path.metadata().ok())
            .and_then(|meta| meta.modified().ok())
            .map(|modified| {
                let dt = chrono::DateTime::<chrono::Local>::from(modified);
                localized_format!(
                    " · compilé le {}",
                    " · built on {}",
                    dt.format("%d/%m/%Y %H:%M")
                )
            })
            .unwrap_or_default();
        format!(
            "Version {} ({}{})",
            env!("CARGO_PKG_VERSION"),
            profile,
            built_at
        )
    })
}

fn style(ctx: &egui::Context) {
    let mut v = ThemeColors::rustyneko().to_egui();
    v.widgets.active.bg_stroke = Stroke::NONE;
    ctx.set_visuals(v);
    let mut s = (*ctx.style()).clone();
    s.spacing.item_spacing = Vec2::new(9.0, 7.0);
    s.spacing.scroll = egui::style::ScrollStyle::solid();
    s.visuals.widgets.active.bg_stroke = Stroke::NONE;
    ctx.set_style(s);
}

type LocalChapterCache = HashMap<PathBuf, (u64, Option<SystemTime>, usize)>;

struct App {
    rx: Receiver<Message>,
    jobs: Sender<Job>,
    download_jobs: Sender<Job>,
    scan_jobs: Sender<Job>,
    search_jobs: Sender<Job>,
    discovery_jobs: Sender<Job>,
    language: Arc<Mutex<Language>>,
    scan_pending: usize,
    scan_total: usize,
    scan_errors: usize,
    verified_this_session: bool,
    scan_found_new_count: usize,
    next_scan: Instant,
    auto_scan_enabled: bool,
    auto_download: bool,
    auto_scan_interval_minutes: u64,
    desktop_notifications: bool,
    log_enabled: bool,
    notifications_open: bool,
    notifications_unread: bool,
    notifications_state_path: PathBuf,
    last_scan_at: Option<SystemTime>,
    queue: Vec<DownloadEntry>,
    queue_open: bool,
    delay: Arc<Mutex<ConnectorDelays>>,
    cbz: Arc<AtomicBool>,
    output_dir: Arc<Mutex<PathBuf>>,
    series_directories: Arc<Mutex<HashMap<String, String>>>,
    reset_chapter_scroll: bool,
    chapter_order: ChapterOrder,
    query: String,
    search_provider: Provider,
    bookmark_filter: String,
    bookmark_source_filter: Option<Provider>,
    theme_json_input: String,
    next_search_id: u64,
    pending_search: Option<u64>,
    search_error: Option<String>,
    hakuneko_bookmarks_path: String,
    bookmarks_file: String,
    bookmarks_path: PathBuf,
    preferences_path: PathBuf,
    results: Vec<Series>,
    discoveries: [DiscoveryRow; 2],
    chapters: Vec<Chapter>,
    chapter_cache: HashMap<String, CachedChapters>,
    chapter_requests_in_flight: HashSet<String>,
    bookmarks: Vec<Series>,
    selected: Option<Series>,
    section: usize,
    status: String,
    busy: bool,
    request_delays: ConnectorDelays,
    export_cbz: bool,
    export_pdf: bool,
    pdf: Arc<AtomicBool>,
    naming_template: String,
    post_download_command: String,
    download_directory: String,
    downloads: Vec<String>,
    only_missing: bool,
    only_unread: bool,
    chapter_filter: String,
    selected_chapters: HashSet<String>,
    last_selected_chapter: Option<String>,
    queue_paused: Arc<AtomicBool>,
    cancelled_downloads: Arc<Mutex<HashSet<String>>>,
    mangadex_language: Arc<Mutex<String>>,
    mangadex_language_choice: String,
    http_proxy: String,
    custom_user_agent: String,
    setup_completed: bool,
    needs_setup: bool,
    setup_error: Option<String>,
    /// Pending (undownloaded) releases. Backed by `pending-chapters.json`.
    new_chapters: Vec<(Series, String)>,
    /// Last released chapters, retained after download and read. Backed by
    /// `new-chapters.json`.
    chapter_history: Vec<(Series, String)>,
    notifications_path: PathBuf,
    pending_notifications_path: PathBuf,
    reader: Option<ReaderState>,
    reader_image_uris: Vec<String>,
    reader_fit_mode: FitMode,
    reader_mode: ReadingMode,
    reader_direction: ReadingDirection,
    reader_zoom: f32,
    reader_cover_offset: bool,
    reader_webtoon_gap: f32,
    reader_fullscreen: bool,
    reader_hide_toolbar: bool,
    reader_toolbar_deadline: Option<Instant>,
    reader_fullscreen_hint_until: Option<Instant>,
    local_chapters: Vec<LocalChapter>,
    local_refresh: Option<std::time::Instant>,
    local_tx: NotifySender,
    local_chapter_cache: Arc<Mutex<LocalChapterCache>>,
    local_scan_in_flight: Arc<AtomicBool>,
    cover_refresh_in_flight: bool,
    missing_covers_cache: Option<(usize, Instant)>,
    missing_covers_scan: Option<Receiver<usize>>,
    has_event_wakeup: bool,
    reader_progress: ProgressStore,
    progress_path: PathBuf,
    progress_save_deadline: Option<Instant>,
    theme_config: ThemeConfig,
    theme_save_deadline: Option<Instant>,
    anilist: crate::anilist::AniListConfig,
    anilist_auth: Option<crate::anilist::AuthSession>,
    anilist_pending: bool,
    anilist_waiting_for_browser: bool,
    anilist_pending_url: Option<String>,
    anilist_viewer: Option<crate::anilist::Viewer>,
    anilist_manual: String,
    anilist_show_token: bool,
    anilist_message: Option<(bool, String)>,
    metadata_pending: bool,
    embed_pending: bool,
}

struct DownloadSettingsFrame {
    directory_sync: Option<Result<bool, String>>,
    #[cfg(test)]
    cbz_rect: egui::Rect,
    #[cfg(test)]
    first_delay_slider_rect: egui::Rect,
}

impl App {
    #[cfg(test)]
    fn new() -> Self {
        let app = Self::new_with_context(None);
        *app.language.lock().unwrap() = Language::French;
        set_language(Language::French);
        app
    }

    fn new_with_context(egui_ctx: Option<egui::Context>) -> Self {
        let (_tx, rx) = mpsc::channel();
        let notify_tx = NotifySender {
            tx: _tx,
            ctx: egui_ctx.clone(),
        };
        let (job_tx, job_rx) = mpsc::channel();
        let (download_jobs, download_rx) = mpsc::channel();
        let (scan_jobs, scan_rx) = mpsc::channel();
        let (search_jobs, search_rx) = mpsc::channel();
        let (discovery_jobs, discovery_rx) = mpsc::channel();
        let preferences_file = preferences_path();
        let preferences = load_preferences_from(&preferences_file);
        crate::archive::set_naming_template(preferences.naming_template.clone());
        let language = Arc::new(Mutex::new(preferences.language));
        set_language(preferences.language);
        let request_delays = preferences.effective_connector_delays();
        let delay = Arc::new(Mutex::new(request_delays));
        let initial_format = preferences
            .output_format
            .unwrap_or(if preferences.export_cbz {
                crate::archive::OutputFormat::Cbz
            } else {
                crate::archive::OutputFormat::Folder
            });
        let cbz = Arc::new(AtomicBool::new(
            initial_format == crate::archive::OutputFormat::Cbz,
        ));
        let pdf = Arc::new(AtomicBool::new(
            initial_format == crate::archive::OutputFormat::Pdf,
        ));
        let connector_gates = Arc::new(Mutex::new(HashMap::<Provider, Arc<Mutex<()>>>::new()));
        let queue_paused = Arc::new(AtomicBool::new(false));
        let cancelled_downloads = Arc::new(Mutex::new(HashSet::<String>::new()));
        let mangadex_language = Arc::new(Mutex::new(preferences.mangadex_language.clone()));
        let needs_setup = needs_first_run_setup(&preferences_file, &preferences);
        let download_directory = if needs_setup {
            String::new()
        } else {
            resolve_download_directory(&preferences)
                .display()
                .to_string()
        };
        let startup_status = if needs_setup {
            text("Configuration initiale requise", "Initial setup required").to_owned()
        } else {
            let download_path = PathBuf::from(&download_directory);
            if download_path.is_dir() {
                text("Prêt", "Ready").to_owned()
            } else {
                std::fs::create_dir_all(&download_path)
                    .map(|_| text("Prêt", "Ready").to_owned())
                    .unwrap_or_else(|error| {
                        localized_format!(
                            "Dossier de téléchargement indisponible : {error}",
                            "Download directory unavailable: {error}"
                        )
                    })
            }
        };
        let output_dir = Arc::new(Mutex::new(PathBuf::from(&download_directory)));
        let series_directories = Arc::new(Mutex::new(preferences.series_directories.clone()));
        let worker_proxy = preferences.http_proxy.clone();
        let worker_user_agent = preferences.custom_user_agent.clone();
        for receiver in [job_rx, download_rx, scan_rx, search_rx, discovery_rx] {
            let worker_tx = notify_tx.clone();
            let worker_delay = delay.clone();
            let worker_cbz = cbz.clone();
            let worker_pdf = pdf.clone();
            let worker_output_dir = output_dir.clone();
            let worker_series_dirs = series_directories.clone();
            let worker_connector_gates = connector_gates.clone();
            let worker_language = language.clone();
            let worker_queue_paused = queue_paused.clone();
            let worker_cancelled = cancelled_downloads.clone();
            let worker_mangadex_lang = mangadex_language.clone();
            let thread_proxy = worker_proxy.clone();
            let thread_ua = worker_user_agent.clone();
            thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let mut builder = Client::builder()
                    .user_agent(if thread_ua.trim().is_empty() {
                        "Mozilla/5.0 RustyNeko/0.1"
                    } else {
                        thread_ua.trim()
                    })
                    .timeout(Duration::from_secs(90));
                if !thread_proxy.trim().is_empty() {
                    if let Ok(proxy) = reqwest::Proxy::all(thread_proxy.trim()) {
                        builder = builder.proxy(proxy);
                    }
                }
                let client = builder.build().unwrap();
                while let Ok(job) = receiver.recv() {
                    set_language(*worker_language.lock().unwrap());
                    if let Job::Download { url, .. } = &job {
                        let mut was_cancelled = worker_cancelled.lock().unwrap().remove(url);
                        while !was_cancelled && worker_queue_paused.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(150));
                            was_cancelled = worker_cancelled.lock().unwrap().remove(url);
                        }
                        if was_cancelled {
                            let _ = worker_tx.send(Message::DownloadCancelled(url.clone()));
                            continue;
                        }
                    }
                    let scan = matches!(&job, Job::Check { .. });
                    let search_id = match &job {
                        Job::Search { id, .. } => Some(*id),
                        _ => None,
                    };
                    let discovery_source = match &job {
                        Job::Discover(source) => Some(*source),
                        _ => None,
                    };
                    let series_url = match &job {
                        Job::Chapters { series_url, .. }
                        | Job::Check { series_url, .. }
                        | Job::Download { series_url, .. } => Some(series_url.clone()),
                        _ => None,
                    };
                    let download_url = match &job {
                        Job::Download { url, .. } => Some(url.clone()),
                        _ => None,
                    };
                    if let Some(url) = &download_url {
                        let _ = worker_tx.send(Message::DownloadStarted(url.clone()));
                    }
                    let delays = *worker_delay.lock().unwrap();
                    let request_delay_ms = delays.for_provider(job.provider());
                    let mangadex_page_ms = delays.mangadex_page_ms;
                    let provider = job.provider();
                    // Keep manual interactive jobs (search, discovery, chapters) free of the
                    // per-provider lock so long downloads or background scans do not stall UI jobs.
                    let is_manual = matches!(
                        job,
                        Job::Search { .. } | Job::Discover(_) | Job::Chapters { .. }
                    );
                    let connector_gate = (!is_manual).then(|| {
                        worker_connector_gates
                            .lock()
                            .unwrap()
                            .entry(provider)
                            .or_insert_with(|| Arc::new(Mutex::new(())))
                            .clone()
                    });
                    let _connector_guard = connector_gate.as_ref().map(|gate| gate.lock().unwrap());
                    if !is_manual {
                        thread::sleep(Duration::from_millis(request_delay_ms));
                    }
                    // Release the configuration lock before network work so the
                    // dashboard can read the destination while a chapter downloads.
                    let job_output_directory = {
                        let base = worker_output_dir.lock().unwrap().clone();
                        let dirs = worker_series_dirs.lock().unwrap();
                        resolve_series_output_directory(&base, &dirs, series_url.as_deref())
                    };
                    let mangadex_lang_filter = worker_mangadex_lang.lock().unwrap().clone();
                    let result = runtime.block_on(run_job(
                        &client,
                        job,
                        &worker_tx,
                        request_delay_ms,
                        mangadex_page_ms,
                        worker_cbz.load(Ordering::Relaxed) && !worker_pdf.load(Ordering::Relaxed),
                        job_output_directory,
                        &mangadex_lang_filter,
                    ));
                    if let Err(e) = result {
                        let message = match (download_url, scan, search_id, discovery_source) {
                            (Some(url), _, _, _) => Message::DownloadFailed(url, e),
                            (_, true, _, _) => {
                                Message::ScanFailed(series_url.unwrap_or_default(), e)
                            }
                            (_, _, Some(id), _) => Message::Search(id, Err(e)),
                            (_, _, _, Some(source)) => Message::Discovery(source, Err(e)),
                            _ => Message::Error(series_url, e),
                        };
                        let _ = worker_tx.send(message);
                    }
                }
            });
        }
        let bookmarks_path = crate::storage::resolve_bookmarks_path(&preferences.bookmarks_file);
        let bookmarks_file = bookmarks_path.display().to_string();
        let bookmarks = load_bookmarks(&bookmarks_path);
        if !bookmarks.is_empty()
            && std::fs::read_to_string(&bookmarks_path).is_ok_and(|raw| !raw.contains('\n'))
        {
            let _ = save_bookmarks(&bookmarks_path, &bookmarks);
        }
        let mut chapter_history = load_notifications(&notifications_path());
        retain_followed_notifications(&mut chapter_history, &bookmarks);
        let pending_notifications_path = pending_notifications_path();
        let mut new_chapters =
            load_pending_notifications(&pending_notifications_path, &chapter_history);
        retain_followed_notifications(&mut new_chapters, &bookmarks);
        let notifications_path = notifications_path();
        let notifications_state_path = notifications_state_path();
        let notifications_unread =
            load_notifications_unread(&notifications_state_path, !new_chapters.is_empty())
                && !new_chapters.is_empty();
        let last_scan_at = load_last_scan(&last_scan_path());
        let theme_config = ThemeConfig::load();
        let theme_json_input = theme_config.colors().to_tagged_json();
        let auto_scan_enabled = preferences.auto_scan_enabled;
        let auto_scan_interval_minutes = preferences.auto_scan_interval_minutes.clamp(1, 1440);
        let desktop_notifications = preferences.desktop_notifications;
        let log_enabled = preferences.log_enabled;
        crate::logger::set_enabled(log_enabled);
        if log_enabled {
            crate::logger::info(format!(
                "RustyNeko GUI started (v{}, log={})",
                env!("CARGO_PKG_VERSION"),
                crate::logger::log_file_path().display()
            ));
        }
        let mut app = Self {
            rx,
            jobs: job_tx,
            download_jobs,
            scan_jobs,
            search_jobs,
            discovery_jobs,
            language,
            scan_pending: 0,
            scan_total: 0,
            scan_errors: 0,
            verified_this_session: false,
            scan_found_new_count: 0,
            next_scan: Instant::now() + Duration::from_secs(auto_scan_interval_minutes * 60),
            auto_scan_enabled,
            auto_download: preferences.auto_download,
            auto_scan_interval_minutes,
            desktop_notifications,
            log_enabled,
            notifications_open: false,
            notifications_unread,
            notifications_state_path,
            last_scan_at,
            queue: Vec::new(),
            queue_open: false,
            delay,
            cbz,
            output_dir,
            series_directories,
            reset_chapter_scroll: false,
            chapter_order: ChapterOrder::default(),
            query: String::new(),
            search_provider: Provider::WeebCentral,
            bookmark_filter: String::new(),
            bookmark_source_filter: None,
            theme_json_input,
            next_search_id: 0,
            pending_search: None,
            search_error: None,
            hakuneko_bookmarks_path: String::new(),
            bookmarks_file,
            bookmarks_path,
            preferences_path: preferences_file,
            results: vec![],
            discoveries: [DiscoverySource::WeebCentral, DiscoverySource::MangaDex]
                .map(|source| DiscoveryRow::load(&source.cache_path())),
            chapters: vec![],
            chapter_cache: HashMap::new(),
            chapter_requests_in_flight: HashSet::new(),
            bookmarks,
            selected: None,
            section: 0,
            status: startup_status,
            busy: false,
            request_delays,
            export_cbz: initial_format == crate::archive::OutputFormat::Cbz,
            export_pdf: initial_format == crate::archive::OutputFormat::Pdf,
            pdf,
            naming_template: preferences.naming_template.clone(),
            post_download_command: preferences.post_download_command.clone(),
            download_directory,
            downloads: vec![],
            only_missing: false,
            only_unread: false,
            chapter_filter: String::new(),
            selected_chapters: HashSet::new(),
            last_selected_chapter: None,
            queue_paused,
            cancelled_downloads,
            mangadex_language,
            mangadex_language_choice: preferences.mangadex_language.clone(),
            http_proxy: preferences.http_proxy.clone(),
            custom_user_agent: preferences.custom_user_agent.clone(),
            setup_completed: preferences.setup_completed || !needs_setup,
            needs_setup,
            setup_error: None,
            new_chapters,
            chapter_history,
            notifications_path,
            pending_notifications_path,
            reader: None,
            reader_image_uris: Vec::new(),
            reader_fit_mode: preferences.reader_fit_mode,
            reader_mode: preferences.reader_mode,
            reader_direction: preferences.reader_direction,
            reader_zoom: preferences.reader_zoom.clamp(0.25, 4.0),
            reader_cover_offset: preferences.reader_cover_offset,
            reader_webtoon_gap: preferences.reader_webtoon_gap.clamp(0.0, 64.0),
            reader_fullscreen: false,
            reader_hide_toolbar: false,
            reader_toolbar_deadline: None,
            reader_fullscreen_hint_until: None,
            local_chapters: Vec::new(),
            local_refresh: None,
            local_tx: notify_tx,
            local_chapter_cache: Arc::new(Mutex::new(HashMap::new())),
            local_scan_in_flight: Arc::new(AtomicBool::new(false)),
            cover_refresh_in_flight: false,
            missing_covers_cache: None,
            missing_covers_scan: None,
            has_event_wakeup: egui_ctx.is_some(),
            progress_path: progress_path(),
            reader_progress: ProgressStore::load(&progress_path()),
            progress_save_deadline: None,
            theme_config,
            theme_save_deadline: None,
            anilist: crate::anilist::AniListConfig::load(),
            anilist_auth: None,
            anilist_pending: false,
            anilist_waiting_for_browser: false,
            anilist_pending_url: None,
            anilist_viewer: None,
            anilist_manual: String::new(),
            anilist_show_token: false,
            anilist_message: None,
            metadata_pending: false,
            embed_pending: false,
        };
        if !app.needs_setup && app.has_event_wakeup && app.auto_download {
            app.resume_detected_downloads();
        }
        app
    }
    fn search_controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(self.section != 3, text("Favoris", "Favorites"))
                .clicked()
            {
                self.section = 2;
            }
            if ui
                .selectable_label(self.section == 3, text("Connecteurs", "Connectors"))
                .clicked()
            {
                self.section = 3;
            }
        });
        if self.section == 3 {
            ui.horizontal(|ui| {
                ui.label("Source");
                egui::ComboBox::from_id_salt("manga-search-provider")
                    .selected_text(self.search_provider.label())
                    .show_ui(ui, |ui| {
                        for provider in SEARCH_PROVIDERS {
                            if ui
                                .selectable_label(
                                    self.search_provider == provider,
                                    provider.label(),
                                )
                                .clicked()
                            {
                                self.select_search_provider(provider);
                            }
                        }
                    });
            });
            let search_input = search_input(ui, &mut self.query);
            let submit_with_enter = search_submitted_by_keyboard(&search_input);
            let submit_with_button = ui
                .add_enabled(
                    self.pending_search.is_none() && !self.query.trim().is_empty(),
                    egui::Button::new(localized_format!(
                        "Rechercher sur {}",
                        "Search on {}",
                        self.search_provider.label()
                    ))
                    .min_size(Vec2::new(ui.available_width(), 32.0)),
                )
                .clicked();
            if submit_with_button || submit_with_enter {
                self.submit_search();
            }
        } else {
            ui.horizontal(|ui| {
                ui.label("Source");
                let selected_label = self
                    .bookmark_source_filter
                    .map(|p| p.label())
                    .unwrap_or(text("Toutes", "All"));
                egui::ComboBox::from_id_salt("bookmark-source-filter")
                    .selected_text(selected_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.bookmark_source_filter,
                            None,
                            text("Toutes", "All"),
                        );
                        for provider in SEARCH_PROVIDERS {
                            ui.selectable_value(
                                &mut self.bookmark_source_filter,
                                Some(provider),
                                provider.label(),
                            );
                        }
                    });
            });
            ui.add_sized(
                [ui.available_width(), 30.0],
                egui::TextEdit::singleline(&mut self.bookmark_filter)
                    .id_salt("bookmark-filter")
                    .hint_text(text("Filtrer les favoris…", "Filter favorites…")),
            );
        }
    }

    fn navigation(&mut self, ui: &mut egui::Ui) {
        let current = match self.section {
            0 => 0,
            4 => 4,
            6 => 6,
            _ => 1,
        };
        let tabs = [
            (0, text("Accueil", "Home")),
            (1, text("Bibliothèque", "Library")),
            (4, text("Paramètres", "Settings")),
            (6, text("Thèmes", "Themes")),
        ];
        for (section, label) in tabs {
            if ui.selectable_label(current == section, label).clicked() {
                self.section = section;
            }
        }
        let pending = self
            .queue
            .iter()
            .filter(|entry| entry.state.active())
            .count();
        let label = if pending == 0 {
            text("Téléchargements", "Downloads").to_owned()
        } else {
            localized_format!("Téléchargements ({pending})", "Downloads ({pending})")
        };
        if ui.selectable_label(self.queue_open, label).clicked() {
            self.queue_open = !self.queue_open;
        }
    }

    fn submit_search(&mut self) {
        if self.pending_search.is_some() {
            return;
        }
        let trimmed = self.query.trim();
        if let Some(provider) = Provider::from_series_url(trimmed) {
            if let Some(existing) = self.bookmarks.iter().find(|b| b.url == trimmed).cloned() {
                self.section = 1;
                self.select_series(existing);
                return;
            }
            if let Ok(parsed) = Url::parse(trimmed) {
                let fallback_title = provider
                    .series_id_from_url(&parsed)
                    .unwrap_or_else(|| trimmed.to_owned());
                let series = Series {
                    provider,
                    title: fallback_title,
                    url: trimmed.to_owned(),
                    cover_url: None,
                    latest_id: String::new(),
                    latest: String::new(),
                };
                self.section = 1;
                self.select_series(series);
                return;
            }
        }
        let id = self.next_search_id;
        let job = match search_job(id, self.search_provider, &self.query) {
            Ok(job) => job,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        self.section = 3;
        self.results.clear();
        self.search_error = None;
        self.next_search_id = id.wrapping_add(1);
        self.status = localized_format!(
            "Recherche sur {}…",
            "Searching on {}…",
            self.search_provider.label()
        );
        match self.search_jobs.send(job) {
            Ok(()) => self.pending_search = Some(id),
            Err(_) => {
                self.status = text(
                    "Le connecteur n’est pas disponible",
                    "The connector is unavailable",
                )
                .into();
                self.search_error = Some(self.status.clone());
            }
        }
    }

    fn select_search_provider(&mut self, provider: Provider) {
        if provider != self.search_provider {
            self.search_provider = provider;
            self.pending_search = None;
            self.search_error = None;
            self.results.clear();
        }
    }
    fn notification_button(&mut self, ui: &mut egui::Ui) -> egui::Rect {
        let bell = ui.add_sized([27.0, 23.0], egui::Button::new(""));
        let c = bell.rect.center();
        let stroke = ui.visuals().widgets.inactive.fg_stroke;
        ui.painter().add(egui::Shape::line(
            vec![
                c + Vec2::new(-6.0, 4.0),
                c + Vec2::new(-4.0, 1.0),
                c + Vec2::new(-4.0, -3.0),
                c + Vec2::new(-2.0, -5.0),
                c + Vec2::new(2.0, -5.0),
                c + Vec2::new(4.0, -3.0),
                c + Vec2::new(4.0, 1.0),
                c + Vec2::new(6.0, 4.0),
                c + Vec2::new(-6.0, 4.0),
            ],
            stroke,
        ));
        ui.painter()
            .circle_filled(c + Vec2::new(0.0, 6.0), 1.3, stroke.color);
        if self.notifications_unread && !self.new_chapters.is_empty() {
            ui.painter().circle_filled(
                bell.rect.right_top() + Vec2::new(-3.0, 3.0),
                3.0,
                ui.visuals().selection.bg_fill,
            );
        }
        let rect = bell.rect;
        if bell
            .on_hover_text(text("Nouveaux chapitres", "New chapters"))
            .clicked()
        {
            self.notifications_open = !self.notifications_open;
            if self.notifications_open {
                self.set_notifications_unread(false);
            }
        }
        rect
    }

    fn refresh_discovery(&mut self, source: DiscoverySource) {
        let row = &mut self.discoveries[source as usize];
        if row.pending {
            return;
        }
        row.error = None;
        match self.discovery_jobs.send(Job::Discover(source)) {
            Ok(()) => row.pending = true,
            Err(_) => {
                row.error = Some(
                    text(
                        "Le connecteur n’est pas disponible",
                        "The connector is unavailable",
                    )
                    .into(),
                )
            }
        }
    }

    fn download_all_new_chapters(&mut self) {
        let updates = self.new_chapters.clone();
        if updates.is_empty() {
            return;
        }
        let (queued_count, _) = self.queue_cached_updates(updates, false);
        self.show_queued_status(queued_count);
    }

    fn resume_detected_downloads(&mut self) {
        let updates = self.new_chapters.clone();
        let (queued_count, recheck) = self.queue_cached_updates(updates, true);
        if !recheck.is_empty() {
            self.queue_favorite_checks(recheck);
        } else if queued_count > 0 {
            self.show_queued_status(queued_count);
        }
    }

    fn queue_cached_updates(
        &mut self,
        updates: Vec<(Series, String)>,
        require_fresh: bool,
    ) -> (usize, Vec<Series>) {
        let mut queued_count = 0;
        let mut recheck = Vec::new();
        for (series, _) in updates {
            let Some(bookmark) = self
                .bookmarks
                .iter()
                .find(|bookmark| bookmark.url == series.url)
            else {
                continue;
            };
            let Some(cached) = self
                .chapter_cache
                .get(&series.url)
                .filter(|cached| !require_fresh || cached.is_fresh())
            else {
                recheck.push(bookmark.clone());
                continue;
            };
            let missing =
                missing_new_chapters(&cached.chapters, bookmark.provider, &bookmark.latest_id);
            queued_count += Self::queue_new_chapters(
                &self.download_jobs,
                &mut self.queue,
                bookmark,
                missing.into_iter(),
            );
        }
        (queued_count, recheck)
    }

    fn show_queued_status(&mut self, queued_count: usize) {
        self.status = if queued_count > 0 {
            localized_format!(
                "{queued_count} nouveau(x) chapitre(s) ajouté(s) aux téléchargements",
                "New chapters queued: {queued_count}"
            )
        } else {
            text(
                "Aucun nouveau chapitre à ajouter aux téléchargements",
                "No new chapters to queue",
            )
            .into()
        };
    }

    fn queue_missing_chapters(&mut self) -> usize {
        let Some(series) = self.selected.clone() else {
            return 0;
        };
        let mut missing: Vec<&Chapter> = self
            .chapters
            .iter()
            .filter(|chapter| !chapter.downloaded)
            .collect();
        self.chapter_order.apply(&mut missing);
        let queued = Self::queue_chapters(
            &self.download_jobs,
            &mut self.queue,
            &series,
            missing.into_iter(),
        );
        self.show_queued_status(queued);
        queued
    }

    fn queue_new_chapters<'a>(
        jobs: &Sender<Job>,
        queue: &mut Vec<DownloadEntry>,
        series: &Series,
        chapters: impl DoubleEndedIterator<Item = &'a Chapter>,
    ) -> usize {
        Self::queue_chapters(jobs, queue, series, chapters.rev())
    }

    fn queue_chapters<'a>(
        jobs: &Sender<Job>,
        queue: &mut Vec<DownloadEntry>,
        series: &Series,
        chapters: impl Iterator<Item = &'a Chapter>,
    ) -> usize {
        let mut queued_count = 0;
        for chapter in chapters {
            let already_active = queue
                .iter()
                .any(|entry| entry.url == chapter.url && entry.state.active());
            if already_active {
                continue;
            }
            let queued = jobs.send(Job::Download {
                provider: chapter.provider,
                url: chapter.url.clone(),
                series_url: series.url.clone(),
                series_title: series.title.clone(),
                chapter_title: chapter.title.clone(),
                scanlation_group_id: chapter.scanlation_group_id.clone(),
                scanlation_group_name: chapter.scanlation_group_name.clone(),
            });
            queue.retain(|entry| entry.url != chapter.url);
            queue.push(DownloadEntry {
                url: chapter.url.clone(),
                title: format!("{} · {}", series.title, chapter.title),
                pages: None,
                job: Some(DownloadJobMeta {
                    provider: chapter.provider,
                    series_url: series.url.clone(),
                    series_title: series.title.clone(),
                    chapter_title: chapter.title.clone(),
                    scanlation_group_id: chapter.scanlation_group_id.clone(),
                    scanlation_group_name: chapter.scanlation_group_name.clone(),
                }),
                state: if queued.is_ok() {
                    queued_count += 1;
                    DownloadState::Queued
                } else {
                    DownloadState::Failed(
                        text(
                            "File de téléchargement indisponible",
                            "The download queue is unavailable",
                        )
                        .into(),
                    )
                },
            });
        }
        queued_count
    }

    fn check_favorites(&mut self) {
        if self.scan_pending == 0 {
            self.queue_favorite_checks(self.bookmarks.clone());
        }
    }

    fn check_favorites_button(&mut self, ui: &mut egui::Ui, idle_label: &str) {
        if self.scan_pending > 0 {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
            let dots = ui.input(|input| (input.time * 4.0) as usize % 3 + 1);
            let checking = text("Vérification", "Checking");
            let total = self.scan_total;
            let checked = total.saturating_sub(self.scan_pending);
            let font = egui::TextStyle::Button.resolve(ui.style());
            let pad = ui.spacing().button_padding;
            let painter = ui.painter();

            // Measure fixed slots so neither the label, the dots' start, nor the
            // counter shifts while dots animate or `checked` grows from 0 to `total`.
            let probe_color = Color32::WHITE;
            let label_width = painter
                .layout_no_wrap(checking.to_string(), font.clone(), probe_color)
                .size()
                .x;
            let label_height = painter
                .layout_no_wrap(checking.to_string(), font.clone(), probe_color)
                .size()
                .y;
            let dots_max_width = painter
                .layout_no_wrap("...".to_string(), font.clone(), probe_color)
                .size()
                .x;
            let count_gap = painter
                .layout_no_wrap(" ".to_string(), font.clone(), probe_color)
                .size()
                .x;
            let max_digit_width = ('0'..='9')
                .map(|d| {
                    painter
                        .layout_no_wrap(d.to_string(), font.clone(), probe_color)
                        .size()
                        .x
                })
                .fold(0.0_f32, f32::max);
            let total_digits = total.to_string().len().max(1);
            let checked_slot_width = max_digit_width * total_digits as f32;
            let total_suffix = format!("/{total}");
            let total_suffix_width = painter
                .layout_no_wrap(total_suffix.clone(), font.clone(), probe_color)
                .size()
                .x;

            let min_width = pad.x * 2.0
                + label_width
                + dots_max_width
                + count_gap
                + checked_slot_width
                + total_suffix_width;
            let min_height = label_height + pad.y * 2.0;

            let response = ui
                .add_enabled(
                    false,
                    egui::Button::new("").min_size(Vec2::new(min_width, min_height)),
                )
                .on_disabled_hover_text(format!("{checked}/{total}"));

            let text_color = ui.style().interact(&response).text_color();
            let rect = response.rect;
            let paint_galley = |x: f32, text_str: String| {
                let galley = ui
                    .painter()
                    .layout_no_wrap(text_str, font.clone(), text_color);
                let y = rect.center().y - galley.size().y * 0.5;
                ui.painter().galley(egui::pos2(x, y), galley, text_color);
            };

            let label_x = rect.left() + pad.x;
            let dots_x = label_x + label_width;
            let count_x = dots_x + dots_max_width + count_gap;
            let suffix_x = count_x + checked_slot_width;

            paint_galley(label_x, checking.to_string());
            paint_galley(dots_x, ".".repeat(dots));
            let checked_str = checked.to_string();
            let checked_width = ui
                .painter()
                .layout_no_wrap(checked_str.clone(), font.clone(), text_color)
                .size()
                .x;
            paint_galley(suffix_x - checked_width, checked_str);
            paint_galley(suffix_x, total_suffix);
        } else if ui
            .add_enabled(!self.bookmarks.is_empty(), egui::Button::new(idle_label))
            .clicked()
        {
            self.check_favorites();
        }
    }

    fn queue_favorite_checks(&mut self, series_to_check: Vec<Series>) {
        if self.scan_pending == 0 {
            self.next_scan =
                Instant::now() + Duration::from_secs(self.auto_scan_interval_minutes.max(1) * 60);
            self.scan_errors = 0;
            self.scan_total = 0;
            self.scan_found_new_count = 0;
        }
        for series in series_to_check {
            if self.chapter_requests_in_flight.contains(&series.url) {
                continue;
            }
            if self
                .scan_jobs
                .send(Job::Check {
                    provider: series.provider,
                    series_url: series.url.clone(),
                    series_title: series.title,
                })
                .is_ok()
            {
                self.chapter_requests_in_flight.insert(series.url);
                self.scan_pending += 1;
                self.scan_total += 1;
            }
        }
        if self.scan_total > 0 {
            self.status = localized_format!(
                "Vérification de {} favori(s)…",
                "Checking {} favorites…",
                self.scan_total
            );
        }
    }

    fn record_new_chapters(&mut self, url: &str, chapters: &[Chapter]) {
        let Some(latest) = chapters.first() else {
            return;
        };
        let mut notification_changed;
        let mut history_changed = false;
        let notification_added;
        let mut bookmark_changed = false;
        let mut download = None;
        {
            let Some(bookmark) = self.bookmarks.iter_mut().find(|series| series.url == url) else {
                return;
            };
            let latest_id = bookmark.provider.chapter_marker(&latest.url);
            let missing = missing_new_chapters(chapters, bookmark.provider, &bookmark.latest_id);
            let detail = (!missing.is_empty()).then(|| missing_chapter_summary(&missing));
            let has_missing_chapters = detail.is_some();
            notification_changed =
                update_series_notification(&mut self.new_chapters, bookmark, detail.clone());
            if cap_notifications(&mut self.new_chapters) {
                notification_changed = true;
            }
            // History keeps the individual releases even after they are
            // downloaded or read, so `new-chapters.json` still lists the latest
            // chapters. `missing` is newest-first; store oldest-first so the
            // 20-entry cap drops the oldest releases.
            for chapter in missing.iter().rev() {
                let already_recorded = self
                    .chapter_history
                    .iter()
                    .any(|(series, title)| series.url == bookmark.url && *title == chapter.title);
                if !already_recorded {
                    self.chapter_history
                        .push((bookmark.clone(), chapter.title.clone()));
                    history_changed = true;
                }
            }
            if cap_notifications(&mut self.chapter_history) {
                history_changed = true;
            }
            notification_added = notification_changed && has_missing_chapters;
            if notification_changed {
                if let Err(error) =
                    save_pending_notifications(&self.pending_notifications_path, &self.new_chapters)
                {
                    let msg = localized_format!(
                        "Impossible d’enregistrer les nouveautés : {error}",
                        "Could not save new chapters: {error}"
                    );
                    log_error_message(&msg);
                }
            }
            if history_changed {
                if let Err(error) =
                    save_notifications(&self.notifications_path, &self.chapter_history)
                {
                    let msg = localized_format!(
                        "Impossible d’enregistrer l’historique des chapitres : {error}",
                        "Could not save chapter history: {error}"
                    );
                    log_error_message(&msg);
                }
            }
            if (bookmark.latest_id.is_empty() || missing.is_empty())
                && (bookmark.latest_id != latest_id || bookmark.latest != latest.title)
            {
                bookmark.latest_id = latest_id;
                bookmark.latest = latest.title.clone();
                bookmark_changed = true;
            }
            if self.auto_download && has_missing_chapters {
                download = Some((bookmark.clone(), missing));
            }
        }
        if let Some((series, chapters)) = download {
            Self::queue_new_chapters(
                &self.download_jobs,
                &mut self.queue,
                &series,
                chapters.into_iter(),
            );
        }
        if bookmark_changed {
            let _ = save_bookmarks(&self.bookmarks_path, &self.bookmarks);
        }
        if notification_added {
            self.scan_found_new_count += 1;
            self.set_notifications_unread(true);
        } else if self.new_chapters.is_empty() {
            self.set_notifications_unread(false);
        }
    }

    fn dismiss_notification(&mut self, url: &str) {
        self.new_chapters.retain(|(series, _)| series.url != url);
        if let Err(error) =
            save_pending_notifications(&self.pending_notifications_path, &self.new_chapters)
        {
            let msg = localized_format!(
                "Impossible d’enregistrer les nouveautés : {error}",
                "Could not save new chapters: {error}"
            );
            log_error_message(&msg);
        }
        if self.new_chapters.is_empty() {
            self.set_notifications_unread(false);
        }
    }

    /// Removes a series from both the pending list and the retained history,
    /// for example when the user stops following it.
    fn forget_series_notifications(&mut self, url: &str) {
        self.dismiss_notification(url);
        self.chapter_history.retain(|(series, _)| series.url != url);
        if let Err(error) = save_notifications(&self.notifications_path, &self.chapter_history) {
            let msg = localized_format!(
                "Impossible d’enregistrer l’historique des chapitres : {error}",
                "Could not save chapter history: {error}"
            );
            log_error_message(&msg);
        }
    }

    fn set_notifications_unread(&mut self, unread: bool) {
        if self.notifications_unread == unread {
            return;
        }
        self.notifications_unread = unread;
        if let Err(error) = save_notifications_unread(&self.notifications_state_path, unread) {
            let msg = localized_format!(
                "Impossible d’enregistrer l’état de la cloche : {error}",
                "Could not save notification state: {error}"
            );
            log_error_message(&msg);
        }
    }

    fn finish_series_scan(&mut self) {
        self.scan_pending = self.scan_pending.saturating_sub(1);
        if self.scan_pending == 0 {
            self.scan_total = 0;
            self.record_scan_finished();
        }
    }

    fn record_scan_finished(&mut self) {
        if self.desktop_notifications && self.scan_found_new_count > 0 {
            send_desktop_notification(
                text("RustyNeko — Nouveaux chapitres", "RustyNeko — New chapters"),
                &localized_format!(
                    "{} manga(s) ont de nouveaux chapitres disponibles.",
                    "New chapters are available for {} manga.",
                    self.scan_found_new_count
                ),
            );
        }
        if !scan_succeeded(self.scan_errors) {
            self.status = localized_format!(
                "Vérification terminée avec {} échec(s) · dernière vérification réussie conservée",
                "Check finished with {} failure(s). The last successful check date was kept.",
                self.scan_errors
            );
            return;
        }
        self.last_scan_at = Some(SystemTime::now());
        self.next_scan =
            Instant::now() + Duration::from_secs(self.auto_scan_interval_minutes.max(1) * 60);
        self.verified_this_session = true;
        if let Err(error) = save_last_scan(&last_scan_path(), self.last_scan_at) {
            let msg = localized_format!(
                "Impossible d’enregistrer la date du dernier contrôle : {error}",
                "Could not save the last check date: {error}"
            );
            log_error_message(&msg);
        }
        self.status = if self.new_chapters.is_empty() {
            text(
                "Vérification terminée : aucun nouveau chapitre",
                "Check finished. No new chapters.",
            )
            .into()
        } else {
            localized_format!(
                "Vérification terminée : {} série(s) avec nouveaux chapitres",
                "Check finished. Series with new chapters: {}",
                self.new_chapters.len()
            )
        };
    }

    fn select_series(&mut self, series: Series) {
        if self.selected.as_ref().map(|s| s.url.as_str()) != Some(series.url.as_str()) {
            self.reset_chapter_scroll = true;
        }
        self.selected = Some(series.clone());
        self.only_missing = false;
        if let Some(cached) = self.chapter_cache.get(&series.url) {
            self.chapters = cached.chapters.clone();
            if cached.is_fresh() {
                self.busy = false;
                self.update_chapter_status();
                return;
            }
        } else {
            self.chapters.clear();
        }
        self.request_chapters(&series);
    }

    fn request_chapters(&mut self, series: &Series) {
        if !self.chapter_requests_in_flight.insert(series.url.clone()) {
            self.busy = true;
            return;
        }
        self.busy = true;
        self.status = localized_format!(
            "Chargement des chapitres de {}…",
            "Loading chapters for {}…",
            series.title
        );
        if self
            .jobs
            .send(Job::Chapters {
                provider: series.provider,
                series_url: series.url.clone(),
                series_title: series.title.clone(),
            })
            .is_err()
        {
            self.chapter_requests_in_flight.remove(&series.url);
            self.busy = false;
            self.status = text(
                "Impossible de démarrer le chargement des chapitres",
                "Could not start loading chapters",
            )
            .into();
        }
    }

    fn trigger_local_library_scan(&mut self) {
        let base = self.output_dir.lock().unwrap().clone();
        if !self.local_scan_in_flight.swap(true, Ordering::SeqCst) {
            self.local_refresh = Some(std::time::Instant::now());
            let scan_tx = self.local_tx.clone();
            let scan_cache = self.local_chapter_cache.clone();
            let scan_flag = self.local_scan_in_flight.clone();
            let language = *self.language.lock().unwrap();
            thread::spawn(move || {
                set_language(language);
                let found = collect_local_chapters_cached(&base, &scan_cache);
                scan_flag.store(false, Ordering::SeqCst);
                let _ = scan_tx.send(Message::LocalChapters(base, found));
            });
        }
    }

    fn cached_missing_covers_count(&mut self, ctx: &egui::Context) -> Option<usize> {
        const TTL: Duration = Duration::from_secs(3);
        if self.bookmarks.is_empty() {
            self.missing_covers_cache = None;
            self.missing_covers_scan = None;
            return Some(0);
        }
        if let Some(scan) = &self.missing_covers_scan {
            match scan.try_recv() {
                Ok(count) => {
                    self.missing_covers_scan = None;
                    self.missing_covers_cache = Some((count, Instant::now()));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    return self.missing_covers_cache.map(|(count, _)| count);
                }
                Err(mpsc::TryRecvError::Disconnected) => self.missing_covers_scan = None,
            }
        }
        if let Some((count, updated_at)) = self.missing_covers_cache {
            if updated_at.elapsed() < TTL {
                return Some(count);
            }
        }

        let bookmarks = self.bookmarks.clone();
        let base = self.output_dir.lock().unwrap().clone();
        let series_directories = self.series_directories.lock().unwrap().clone();
        let ctx = ctx.clone();
        let (sender, receiver) = mpsc::channel();
        self.missing_covers_scan = Some(receiver);
        thread::spawn(move || {
            let count = bookmarks
                .iter()
                .filter(|series| {
                    let output_root = resolve_series_output_directory(
                        &base,
                        &series_directories,
                        Some(&series.url),
                    );
                    !has_series_cover(&series_cover_directory(&output_root, series))
                })
                .count();
            if sender.send(count).is_ok() {
                ctx.request_repaint();
            }
        });
        self.missing_covers_cache.map(|(count, _)| count)
    }

    fn refresh_missing_covers(&mut self) {
        if self.cover_refresh_in_flight {
            return;
        }
        let targets: Vec<(Series, PathBuf)> = self
            .bookmarks
            .iter()
            .filter_map(|series| {
                let output_root = self.effective_output_directory(&series.url);
                (!has_series_cover(&series_cover_directory(&output_root, series)))
                    .then(|| (series.clone(), output_root))
            })
            .collect();
        if targets.is_empty() {
            self.status = text(
                "Toutes les séries ont déjà une cover locale",
                "All bookmarked series already have a local cover",
            )
            .into();
            return;
        }
        let total = targets.len();
        if self.scan_jobs.send(Job::RefreshCovers { targets }).is_ok() {
            self.cover_refresh_in_flight = true;
            self.status = localized_format!(
                "Recherche des covers AniList (0/{total})…",
                "Searching AniList covers (0/{total})…"
            );
        } else {
            self.status = text(
                "Impossible de démarrer la recherche de covers",
                "Could not start cover refresh",
            )
            .into();
        }
    }

    fn metadata_targets(&self) -> Vec<(String, PathBuf)> {
        let output_root = self.output_dir.lock().unwrap().clone();
        let series_directories = self.series_directories.lock().unwrap();
        collect_metadata_targets(&output_root, &self.bookmarks, &series_directories)
    }

    fn write_library_metadata(&mut self) {
        if self.metadata_pending || self.embed_pending {
            return;
        }
        let targets = self.metadata_targets();
        if targets.is_empty() {
            self.status = text(
                "Aucun dossier de manga avec des chapitres à enrichir",
                "No manga folder with chapters to enrich",
            )
            .into();
            return;
        }
        let total = targets.len();
        let token = self.anilist.access_token.trim().to_owned();
        if self
            .scan_jobs
            .send(Job::WriteMetadata { targets, token })
            .is_ok()
        {
            self.metadata_pending = true;
            self.status = localized_format!(
                "Récupération des métadonnées AniList (0/{total})…",
                "Fetching AniList metadata (0/{total})…"
            );
        } else {
            self.status = text(
                "Impossible de démarrer la récupération des métadonnées",
                "Could not start metadata retrieval",
            )
            .into();
        }
    }

    fn embed_library_metadata(&mut self) {
        if self.metadata_pending || self.embed_pending {
            return;
        }
        let targets = self.metadata_targets();
        if targets.is_empty() {
            self.status = text(
                "Aucun dossier de manga avec des chapitres à traiter",
                "No manga folder with chapters to process",
            )
            .into();
            return;
        }
        let total = targets.len();
        let token = self.anilist.access_token.trim().to_owned();
        if self
            .scan_jobs
            .send(Job::EmbedMetadata { targets, token })
            .is_ok()
        {
            self.embed_pending = true;
            self.status = localized_format!(
                "Intégration de ComicInfo.xml dans les CBZ (0/{total})…",
                "Embedding ComicInfo.xml into CBZs (0/{total})…"
            );
        } else {
            self.status = text(
                "Impossible de démarrer l’intégration dans les CBZ",
                "Could not start embedding into CBZs",
            )
            .into();
        }
    }

    fn effective_output_directory(&self, series_url: &str) -> PathBuf {
        let base = self.output_dir.lock().unwrap().clone();
        let dirs = self.series_directories.lock().unwrap();
        resolve_series_output_directory(&base, &dirs, Some(series_url))
    }

    fn set_series_directory(&mut self, series: &Series, picked: PathBuf) -> Result<(), String> {
        let Some(picked) = normalize_directory_input(&picked.to_string_lossy()) else {
            return Err(text("Indique un dossier valide", "Enter a valid folder").into());
        };
        if !picked.is_dir() {
            std::fs::create_dir_all(&picked).map_err(|error| {
                localized_format!(
                    "Impossible de créer le dossier : {error}",
                    "Could not create the folder: {error}"
                )
            })?;
        }
        let series_norm = normalized_title(&series.title);
        let root = match picked.file_name().and_then(|n| n.to_str()) {
            Some(name) if !series_norm.is_empty() && normalized_title(name) == series_norm => {
                picked.parent().unwrap_or(&picked).to_path_buf()
            }
            _ => picked,
        };
        {
            let mut dirs = self.series_directories.lock().unwrap();
            dirs.insert(series.url.clone(), root.display().to_string());
        }
        self.persist_preferences()?;
        self.chapter_cache.remove(&series.url);
        if self.selected.as_ref().map(|s| s.url.as_str()) == Some(series.url.as_str()) {
            self.request_chapters(series);
        }
        self.status = localized_format!(
            "Dossier personnalisé défini pour {}",
            "Custom folder set for {}",
            series.title
        );
        Ok(())
    }

    fn reset_series_directory(&mut self, series: &Series) -> Result<(), String> {
        let removed = {
            let mut dirs = self.series_directories.lock().unwrap();
            dirs.remove(&series.url).is_some()
        };
        if !removed {
            return Ok(());
        }
        self.persist_preferences()?;
        self.chapter_cache.remove(&series.url);
        if self.selected.as_ref().map(|s| s.url.as_str()) == Some(series.url.as_str()) {
            self.request_chapters(series);
        }
        self.status = localized_format!(
            "Dossier réinitialisé pour {}",
            "Folder reset for {}",
            series.title
        );
        Ok(())
    }

    fn import_preferences_file(&mut self, path: &Path) -> Result<(), String> {
        let bytes = std::fs::read(path).map_err(|error| {
            localized_format!(
                "Impossible de lire le fichier : {error}",
                "Could not read the file: {error}"
            )
        })?;
        let imported: Preferences = serde_json::from_slice(&bytes).map_err(|error| {
            localized_format!("JSON invalide : {error}", "Invalid JSON: {error}")
        })?;
        let delays = imported.effective_connector_delays();
        self.request_delays = delays;
        self.naming_template = imported.naming_template.clone();
        crate::archive::set_naming_template(self.naming_template.clone());
        self.export_cbz = imported.export_cbz;
        self.auto_scan_enabled = imported.auto_scan_enabled;
        self.auto_download = imported.auto_download;
        self.auto_scan_interval_minutes = imported.auto_scan_interval_minutes.clamp(1, 1440);
        self.desktop_notifications = imported.desktop_notifications;
        self.log_enabled = imported.log_enabled;
        crate::logger::set_enabled(self.log_enabled);
        self.next_scan = Instant::now() + Duration::from_secs(self.auto_scan_interval_minutes * 60);
        *self.delay.lock().unwrap() = delays;
        self.cbz.store(imported.export_cbz, Ordering::Relaxed);
        if !imported.series_directories.is_empty() {
            let mut dirs = self.series_directories.lock().unwrap();
            for (url, folder) in imported.series_directories {
                if let Some(norm) = normalize_directory_input(&folder) {
                    dirs.insert(url, norm.display().to_string());
                }
            }
        }
        if let Some(dir) = normalize_directory_input(&imported.download_directory) {
            self.apply_download_directory(dir)?;
        } else {
            self.persist_preferences()?;
            self.chapter_cache.clear();
            if let Some(series) = self.selected.clone() {
                self.request_chapters(&series);
            }
        }
        self.status = text(
            "Règles et paramètres importés",
            "Rules and settings imported",
        )
        .into();
        Ok(())
    }

    fn export_preferences_file(&self, path: &Path) -> Result<(), String> {
        let active_directory = self.output_dir.lock().unwrap().display().to_string();
        let preferences = self.current_preferences_with_directory(active_directory);
        save_preferences_to(path, &preferences)
    }

    fn current_preferences_with_directory(&self, download_directory: String) -> Preferences {
        Preferences {
            language: *self.language.lock().unwrap(),
            request_delay_ms: Some(self.request_delays.weebcentral_ms),
            export_cbz: self.export_cbz,
            download_directory,
            connector_delays: Some(self.request_delays),
            bookmarks_file: self.bookmarks_path.display().to_string(),
            series_directories: self.series_directories.lock().unwrap().clone(),
            auto_scan_enabled: self.auto_scan_enabled,
            auto_download: self.auto_download,
            auto_scan_interval_minutes: self.auto_scan_interval_minutes,
            desktop_notifications: self.desktop_notifications,
            log_enabled: self.log_enabled,
            reader_fit_mode: self.reader_fit_mode,
            reader_mode: self.reader_mode,
            reader_direction: self.reader_direction,
            reader_zoom: self.reader_zoom,
            reader_cover_offset: self.reader_cover_offset,
            reader_webtoon_gap: self.reader_webtoon_gap,
            mangadex_language: self.mangadex_language_choice.clone(),
            http_proxy: self.http_proxy.clone(),
            custom_user_agent: self.custom_user_agent.clone(),
            setup_completed: self.setup_completed,
            output_format: Some(if self.export_pdf {
                crate::archive::OutputFormat::Pdf
            } else if self.export_cbz {
                crate::archive::OutputFormat::Cbz
            } else {
                crate::archive::OutputFormat::Folder
            }),
            naming_template: self.naming_template.clone(),
            post_download_command: self.post_download_command.clone(),
        }
    }

    fn persist_preferences(&self) -> Result<(), String> {
        let active_directory = self.output_dir.lock().unwrap().display().to_string();
        let preferences = self.current_preferences_with_directory(active_directory);
        save_preferences_to(&self.preferences_path, &preferences)
    }

    fn select_language(&mut self, language: Language) {
        let previous = *self.language.lock().unwrap();
        *self.language.lock().unwrap() = language;
        set_language(language);
        if let Err(error) = self.persist_preferences() {
            *self.language.lock().unwrap() = previous;
            set_language(previous);
            self.status = error;
            return;
        }
        self.status = text("Langue enregistrée", "Language saved").into();
        self.search_error = None;
        for row in &mut self.discoveries {
            row.error = None;
        }
        self.local_refresh = None;
    }

    fn language_setting(&mut self, ui: &mut egui::Ui) {
        let current = *self.language.lock().unwrap();
        let mut selected = current;
        ui.horizontal(|ui| {
            ui.label(text("Langue", "Language"));
            egui::ComboBox::from_id_salt("interface-language")
                .selected_text(match current {
                    Language::French => "Français",
                    Language::English => "English",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut selected, Language::French, "Français");
                    ui.selectable_value(&mut selected, Language::English, "English");
                });
        });
        if selected != current {
            self.select_language(selected);
            ui.ctx().request_repaint();
        }
    }

    fn sync_download_preferences(&mut self) -> Result<bool, String> {
        let cbz_changed = self.cbz.load(Ordering::Relaxed) != self.export_cbz;
        let delay_changed = *self.delay.lock().unwrap() != self.request_delays;
        if !cbz_changed && !delay_changed {
            return Ok(false);
        }
        self.persist_preferences()?;
        self.cbz.store(self.export_cbz, Ordering::Relaxed);
        *self.delay.lock().unwrap() = self.request_delays;
        Ok(true)
    }

    fn sync_download_preferences_with_status(&mut self) {
        match self.sync_download_preferences() {
            Ok(true) => {
                self.status = text("Préférences enregistrées", "Settings saved").into();
            }
            Ok(false) => {}
            Err(error) => {
                self.status = error;
            }
        }
    }

    fn sync_pending_settings(&mut self) {
        self.sync_download_preferences_with_status();
        self.sync_pending_download_directory();
    }

    fn sync_pending_download_directory(&mut self) {
        let current = self.output_dir.lock().unwrap().clone();
        let pending = normalize_directory_input(&self.download_directory);
        if pending.as_ref() != Some(&current) {
            let input = PathBuf::from(&self.download_directory);
            match self.apply_download_directory(input) {
                Ok(true) => {
                    self.status = text(
                        "Dossier de téléchargement mis à jour",
                        "Download folder updated",
                    )
                    .into();
                }
                Ok(false) => {}
                Err(error) => {
                    self.status = error;
                }
            }
        }
    }

    fn apply_download_directory(&mut self, directory: PathBuf) -> Result<bool, String> {
        let Some(directory) = normalize_directory_input(&directory.to_string_lossy()) else {
            return Err(text(
                "Indique un dossier de destination",
                "Enter a destination folder",
            )
            .into());
        };
        if !directory.is_dir() {
            std::fs::create_dir_all(&directory).map_err(|error| {
                localized_format!(
                    "Impossible de créer le dossier : {error}",
                    "Could not create the folder: {error}"
                )
            })?;
        }
        if !directory.is_dir() {
            return Err(text(
                "Le chemin choisi n’est pas un dossier",
                "The selected path is not a folder",
            )
            .into());
        }
        let normalized_display = directory.display().to_string();
        let candidate = self.current_preferences_with_directory(normalized_display.clone());
        save_preferences_to(&self.preferences_path, &candidate)?;
        let changed = {
            let mut current = self.output_dir.lock().unwrap();
            let changed = *current != directory;
            *current = directory.clone();
            changed
        };
        self.download_directory = normalized_display;
        if changed {
            self.chapter_cache.clear();
            self.local_chapters.clear();
            self.local_chapter_cache.lock().unwrap().clear();
            self.local_refresh = None;
            self.trigger_local_library_scan();
            if let Some(series) = self.selected.clone() {
                let series_id = series
                    .provider
                    .series_id_from_url(
                        &Url::parse(&series.url)
                            .unwrap_or_else(|_| Url::parse("https://weebcentral.com/").unwrap()),
                    )
                    .unwrap_or_default();
                let mut index = crate::archive::SeriesDownloadIndex::new(
                    &directory,
                    series.provider.id(),
                    &series_id,
                    &series.title,
                );
                for chapter in &mut self.chapters {
                    let chapter_id = chapter
                        .url
                        .parse::<Url>()
                        .ok()
                        .and_then(|url| chapter.provider.chapter_id_from_url(&url))
                        .unwrap_or_else(|| chapter.url.clone());
                    chapter.downloaded = index.has_chapter(&chapter.title, &chapter_id);
                }
                if !self.chapters.is_empty() {
                    self.chapter_cache.insert(
                        series.url.clone(),
                        CachedChapters {
                            loaded_at: Instant::now(),
                            chapters: self.chapters.clone(),
                        },
                    );
                }
                self.update_chapter_status();
            }
        }
        Ok(changed)
    }

    fn download_settings_ui(&mut self, ui: &mut egui::Ui) -> DownloadSettingsFrame {
        ui.label(
            RichText::new(text("Téléchargements", "Downloads"))
                .strong()
                .size(17.0),
        );
        let cbz_response = ui.checkbox(
            &mut self.export_cbz,
            text(
                "Créer une archive CBZ après le téléchargement",
                "Create a CBZ archive after downloading",
            ),
        );
        if cbz_response.changed() {
            if self.export_cbz {
                self.export_pdf = false;
            }
            self.pdf.store(self.export_pdf, Ordering::Relaxed);
            self.sync_download_preferences_with_status();
        }
        let pdf_response = ui.checkbox(
            &mut self.export_pdf,
            text(
                "Créer un fichier PDF après le téléchargement",
                "Create a PDF file after downloading",
            ),
        );
        if pdf_response.changed() {
            if self.export_pdf {
                self.export_cbz = false;
            }
            self.pdf.store(self.export_pdf, Ordering::Relaxed);
            self.sync_download_preferences_with_status();
        }
        ui.horizontal(|ui| {
            ui.label(text("Modèle de nommage", "Naming template"));
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.naming_template)
                    .desired_width(220.0)
                    .hint_text("{series}/{chapter}"),
            );
            if response.changed() {
                crate::archive::set_naming_template(self.naming_template.clone());
            }
        });
        ui.label(
            RichText::new(text(
                "Placeholders : {series}, {chapter}, {number}, {provider}, {group}. {number} extrait le chiffre du titre (ex. « Chapitre 12.5 » -> 12.5).",
                "Placeholders: {series}, {chapter}, {number}, {provider}, {group}. {number} extracts the title number (e.g. “Chapter 12.5” -> 12.5).",
            ))
            .small()
            .color(crate::theme::weak_text(ui.visuals())),
        );
        ui.horizontal(|ui| {
            ui.label(text("Hook post-téléchargement", "Post-download command"));
            ui.add(
                egui::TextEdit::singleline(&mut self.post_download_command)
                    .desired_width(240.0)
                    .hint_text("RUSTYNEKO_FILE"),
            );
        });
        ui.add_space(8.0);
        ui.label(text(
            "Délai entre requêtes, réglable par source",
            "Request delay by source",
        ));
        let mut delay_committed = false;
        let mut first_delay_slider_rect = egui::Rect::NOTHING;
        for (index, (label, delay, minimum)) in [
            (
                text(
                    "WeebCentral (entre chapitres)",
                    "WeebCentral (between chapters)",
                ),
                &mut self.request_delays.weebcentral_ms,
                0,
            ),
            ("MangaDex (API)", &mut self.request_delays.mangadex_ms, 1600),
            (
                text("MangaDex (pages @Home)", "MangaDex (@Home pages)"),
                &mut self.request_delays.mangadex_page_ms,
                0,
            ),
            ("MangaPill", &mut self.request_delays.mangapill_ms, 900),
            ("MangaDot", &mut self.request_delays.mangadot_ms, 900),
        ]
        .into_iter()
        .enumerate()
        {
            ui.horizontal(|ui| {
                ui.label(label);
                let response = ui.add(
                    egui::Slider::new(delay, minimum..=60_000)
                        .suffix(" ms")
                        .step_by(250.0),
                );
                if index == 0 {
                    first_delay_slider_rect = response.rect;
                }
                if response.drag_stopped() || response.lost_focus() {
                    delay_committed = true;
                }
            });
        }
        if delay_committed {
            self.sync_download_preferences_with_status();
        }
        ui.label(
            RichText::new(text(
                "MangaDex garde un minimum de 1 600 ms.",
                "MangaDex waits at least 1,600 ms between requests.",
            ))
            .small()
            .color(crate::theme::weak_text(ui.visuals())),
        );
        ui.label(text("Dossier de destination", "Destination folder"));
        let mut directory_sync_result = None;
        ui.horizontal_wrapped(|ui| {
            let path_edit = ui.text_edit_singleline(&mut self.download_directory);
            let browse_clicked = ui.button(text("Parcourir…", "Browse…")).clicked();
            let enter_pressed =
                path_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let mut picked_folder = false;
            if browse_clicked {
                let mut dialog = rfd::FileDialog::new().set_title(text(
                    "Choisir le dossier des mangas téléchargés",
                    "Choose a folder for manga downloads",
                ));
                if let Some(current) =
                    normalize_directory_input(&self.download_directory).filter(|path| path.is_dir())
                {
                    dialog = dialog.set_directory(current);
                }
                if let Some(path) = dialog.pick_folder() {
                    picked_folder = true;
                    let result = self.apply_download_directory(path);
                    match &result {
                        Ok(_) => {
                            self.status = text(
                                "Dossier de téléchargement mis à jour",
                                "Download folder updated",
                            )
                            .into();
                        }
                        Err(error) => self.status = error.clone(),
                    }
                    directory_sync_result = Some(result);
                }
            }
            if !picked_folder
                && (enter_pressed
                    || (path_edit.lost_focus()
                        && normalize_directory_input(&self.download_directory).as_ref()
                            != Some(&*self.output_dir.lock().unwrap())))
            {
                let directory = PathBuf::from(&self.download_directory);
                let result = self.apply_download_directory(directory);
                match &result {
                    Ok(_) => {
                        self.status = text(
                            "Dossier de téléchargement mis à jour",
                            "Download folder updated",
                        )
                        .into();
                    }
                    Err(error) => self.status = error.clone(),
                }
                directory_sync_result = Some(result);
            }
        });
        ui.label(
            RichText::new(text(
                "Téléchargement séquentiel pour limiter la charge du site.",
                "Chapters download one at a time to limit load on the source.",
            ))
            .small()
            .color(crate::theme::weak_text(ui.visuals())),
        );
        #[cfg(not(test))]
        let _ = first_delay_slider_rect;
        DownloadSettingsFrame {
            directory_sync: directory_sync_result,
            #[cfg(test)]
            cbz_rect: cbz_response.rect,
            #[cfg(test)]
            first_delay_slider_rect,
        }
    }

    fn update_chapter_status(&mut self) {
        let missing = self
            .chapters
            .iter()
            .filter(|chapter| !chapter.downloaded)
            .count();
        self.status = localized_format!(
            "{} chapitre(s) · {} manquant(s)",
            "{} chapter(s) · {} missing",
            self.chapters.len(),
            missing
        );
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Message::Search(id, result) => {
                    if self.pending_search != Some(id) {
                        continue;
                    }
                    self.pending_search = None;
                    match result {
                        Ok(series) => {
                            self.results = series;
                            self.status = localized_format!(
                                "{} résultat(s) trouvé(s)",
                                "Results found: {}",
                                self.results.len()
                            );
                        }
                        Err(error) => {
                            self.status = error.clone();
                            self.search_error = Some(error);
                        }
                    }
                }
                Message::Discovery(source, result) => {
                    self.discoveries[source as usize].finish(result, &source.cache_path());
                }
                Message::Chapters {
                    series_url,
                    output_directory,
                    scan,
                    mut chapters,
                } => {
                    self.chapter_requests_in_flight.remove(&series_url);
                    if self.effective_output_directory(&series_url) != output_directory {
                        if scan {
                            self.finish_series_scan();
                        }
                        continue;
                    }
                    for chapter in chapters.iter_mut().filter(|chapter| !chapter.downloaded) {
                        chapter.downloaded = self
                            .queue
                            .iter()
                            .any(|entry| entry.completed_in(&chapter.url, &output_directory));
                    }
                    if scan
                        || (self.auto_download
                            && self
                                .new_chapters
                                .iter()
                                .any(|(series, _)| series.url == series_url))
                    {
                        self.record_new_chapters(&series_url, &chapters);
                    }
                    if self
                        .selected
                        .as_ref()
                        .is_some_and(|series| series.url == series_url)
                    {
                        self.busy = false;
                        self.chapters = chapters.clone();
                        self.update_chapter_status();
                    }
                    if self.chapter_cache.len() >= CHAPTER_CACHE_CAPACITY
                        && !self.chapter_cache.contains_key(&series_url)
                    {
                        if let Some(oldest) = self
                            .chapter_cache
                            .iter()
                            .min_by_key(|(_, entry)| entry.loaded_at)
                            .map(|(url, _)| url.clone())
                        {
                            self.chapter_cache.remove(&oldest);
                        }
                    }
                    self.chapter_cache.insert(
                        series_url,
                        CachedChapters {
                            loaded_at: Instant::now(),
                            chapters,
                        },
                    );
                    if scan {
                        self.finish_series_scan();
                    }
                }
                Message::ScanFailed(series_url, error) => {
                    self.chapter_requests_in_flight.remove(&series_url);
                    self.scan_errors += 1;
                    self.finish_series_scan();
                    if self
                        .selected
                        .as_ref()
                        .is_some_and(|series| series.url == series_url)
                    {
                        self.busy = false;
                        self.status = localized_format!(
                            "Échec du chargement des chapitres : {error}",
                            "Could not load chapters: {error}"
                        );
                    } else if error.contains("429") || error.contains("Rate limit") {
                        self.status = error.clone();
                    }
                    crate::logger::write_stderr(localized_format!(
                        "Contrôle des favoris : {error}",
                        "Could not check favorites: {error}"
                    ));
                }
                Message::DownloadStarted(url) => {
                    if let Some(entry) = self.queue.iter_mut().find(|entry| entry.url == url) {
                        entry.state = DownloadState::Running;
                    }
                }
                Message::DownloadCancelled(url) => {
                    self.queue.retain(|entry| entry.url != url);
                }
                Message::DownloadProgress(url, completed, total) => {
                    if let Some(entry) = self.queue.iter_mut().find(|entry| entry.url == url) {
                        entry.pages = Some((completed, total));
                    }
                }
                Message::DownloadFailed(url, error) => {
                    self.status = localized_format!(
                        "Échec du téléchargement : {error}",
                        "Download failed: {error}"
                    );
                    if let Some(entry) = self.queue.iter_mut().find(|entry| entry.url == url) {
                        entry.state = DownloadState::Failed(error);
                    }
                }
                Message::Downloaded {
                    mut path,
                    chapter_url,
                } => {
                    if self.export_pdf && Path::new(&path).is_dir() {
                        let pdf_path = Path::new(&path).with_extension("pdf");
                        if crate::archive::create_pdf_from_dir(Path::new(&path), &pdf_path).is_ok()
                        {
                            let _ = std::fs::remove_dir_all(&path);
                            path = pdf_path.display().to_string();
                        }
                    }
                    self.local_refresh = None;
                    if let Some(entry) =
                        self.queue.iter_mut().find(|entry| entry.url == chapter_url)
                    {
                        entry.state = DownloadState::Complete(PathBuf::from(&path));
                    }
                    if Path::new(&path).starts_with(&*self.output_dir.lock().unwrap()) {
                        for chapter in self
                            .chapters
                            .iter_mut()
                            .chain(
                                self.chapter_cache
                                    .values_mut()
                                    .flat_map(|entry| &mut entry.chapters),
                            )
                            .filter(|chapter| chapter.url == chapter_url)
                        {
                            chapter.downloaded = true;
                        }
                    }
                    if !self.post_download_command.trim().is_empty() {
                        spawn_post_download_command(&self.post_download_command, &path);
                    }
                    self.downloads.insert(0, path);
                    let to_dismiss: Vec<String> = self
                        .new_chapters
                        .iter()
                        .filter_map(|(series, _)| {
                            let cached = self.chapter_cache.get(&series.url)?;
                            let marker = self
                                .bookmarks
                                .iter()
                                .find(|b| b.url == series.url)
                                .map(|b| b.latest_id.as_str())
                                .unwrap_or(series.latest_id.as_str());
                            missing_new_chapters(&cached.chapters, series.provider, marker)
                                .is_empty()
                                .then(|| series.url.clone())
                        })
                        .collect();
                    for url in to_dismiss {
                        self.dismiss_notification(&url);
                    }
                }
                Message::LocalChapters(scanned_base, chapters) => {
                    if *self.output_dir.lock().unwrap() == scanned_base {
                        self.local_chapters = chapters;
                    } else {
                        self.local_refresh = None;
                        self.trigger_local_library_scan();
                    }
                }
                Message::CoverProgress(done, total) => {
                    self.status = localized_format!(
                        "Recherche des covers AniList ({done}/{total})…",
                        "Searching AniList covers ({done}/{total})…"
                    );
                }
                Message::CoversRefreshed {
                    updated,
                    skipped,
                    errors,
                    paths,
                } => {
                    self.cover_refresh_in_flight = false;
                    self.missing_covers_cache = None;
                    self.missing_covers_scan = None;
                    if !paths.is_empty() {
                        for (series_url, cover_path) in paths {
                            if let Some(bookmark) =
                                self.bookmarks.iter_mut().find(|b| b.url == series_url)
                            {
                                bookmark.cover_url = Some(cover_path);
                            }
                        }
                        let _ = save_bookmarks(&self.bookmarks_path, &self.bookmarks);
                    }
                    self.status = localized_format!(
                        "Covers mises à jour : {updated} téléchargée(s), {skipped} introuvable(s), {errors} erreur(s)",
                        "Covers updated: {updated} downloaded, {skipped} not found, {errors} error(s)"
                    );
                }
                Message::MetadataProgress(done, total) => {
                    self.status = localized_format!(
                        "Récupération des métadonnées AniList ({done}/{total})…",
                        "Fetching AniList metadata ({done}/{total})…"
                    );
                }
                Message::MetadataWritten {
                    written,
                    unmatched,
                    errors,
                } => {
                    self.metadata_pending = false;
                    self.status = localized_format!(
                        "ComicInfo.xml : {written} écrit(s), {unmatched} introuvable(s) sur AniList, {errors} erreur(s)",
                        "ComicInfo.xml: {written} written, {unmatched} not found on AniList, {errors} error(s)"
                    );
                }
                Message::EmbedProgress(done, total) => {
                    self.status = localized_format!(
                        "Intégration de ComicInfo.xml dans les CBZ ({done}/{total})…",
                        "Embedding ComicInfo.xml into CBZs ({done}/{total})…"
                    );
                }
                Message::MetadataEmbedded {
                    embedded,
                    unchanged,
                    errors,
                    unmatched,
                } => {
                    self.embed_pending = false;
                    self.status = localized_format!(
                        "Intégration CBZ : {embedded} mis à jour, {unchanged} déjà à jour, {unmatched} sans métadonnées, {errors} erreur(s)",
                        "CBZ embedding: {embedded} updated, {unchanged} already up to date, {unmatched} without metadata, {errors} error(s)"
                    );
                }
                Message::Error(series_url, error) => {
                    self.cover_refresh_in_flight = false;
                    self.metadata_pending = false;
                    self.embed_pending = false;
                    crate::logger::error(format!(
                        "Erreur job ({}): {error}",
                        series_url.as_deref().unwrap_or("global")
                    ));
                    if let Some(series_url) = series_url {
                        self.chapter_requests_in_flight.remove(&series_url);
                        if self
                            .selected
                            .as_ref()
                            .is_some_and(|series| series.url == series_url)
                        {
                            self.busy = false;
                        }
                    }
                    self.status = error;
                }
            }
        }
    }
    fn bookmark(&mut self, item: &Series) {
        if self.bookmarks.iter().any(|b| b.url == item.url) {
            self.status = text("Déjà dans les favoris", "Already in favorites").into();
            return;
        }
        let mut b = item.clone();
        b.latest = text("À vérifier", "Not yet checked").into();
        self.bookmarks.push(b);
        sort_bookmarks(&mut self.bookmarks);
        match save_bookmarks(&self.bookmarks_path, &self.bookmarks) {
            Ok(()) => {
                self.status = text("Série ajoutée aux favoris", "Series added to favorites").into();
            }
            Err(error) => {
                self.bookmarks.retain(|entry| entry.url != item.url);
                self.status = error;
            }
        }
    }

    fn import_hakuneko_bookmarks(&mut self) {
        let path = self.hakuneko_bookmarks_path.trim();
        if path.is_empty() {
            self.status = text(
                "Indique le chemin du fichier hakuneko.bookmarks",
                "Enter the path to the hakuneko.bookmarks file",
            )
            .into();
            return;
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.status = localized_format!(
                    "Impossible de lire le fichier : {error}",
                    "Could not read the file: {error}"
                );
                return;
            }
        };
        let report = match crate::bookmark_import::parse_hakuneko_bookmarks(&bytes) {
            Ok(report) => report,
            Err(error) => {
                self.status = localized_format!(
                    "Fichier HakuNeko invalide : {error}",
                    "Invalid HakuNeko file: {error}"
                );
                return;
            }
        };

        let mut known = self
            .bookmarks
            .iter()
            .filter_map(|series| {
                let url = Url::parse(&series.url).ok()?;
                Some((series.provider, series.provider.series_id_from_url(&url)?))
            })
            .collect::<std::collections::HashSet<_>>();
        let mut imported = 0usize;
        let mut duplicates = report.duplicates;
        for bookmark in report.bookmarks {
            let Ok(url) = Url::parse(&bookmark.url) else {
                continue;
            };
            let Some(id) = bookmark.provider.series_id_from_url(&url) else {
                continue;
            };
            if !known.insert((bookmark.provider, id)) {
                duplicates += 1;
                continue;
            }
            self.bookmarks.push(Series {
                title: bookmark.title,
                url: bookmark.url,
                latest: text("À vérifier", "Not yet checked").into(),
                provider: bookmark.provider,
                cover_url: None,
                latest_id: String::new(),
            });
            imported += 1;
        }
        sort_bookmarks(&mut self.bookmarks);
        if let Err(error) = save_bookmarks(&self.bookmarks_path, &self.bookmarks) {
            self.status = error;
            return;
        }
        let unsupported_connectors = report
            .unsupported_connectors
            .into_iter()
            .map(|(connector, count)| format!("{count} {connector}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.status = localized_format!(
            "{imported} favori(s) importé(s), {duplicates} déjà présents{}",
            "Favorites imported: {imported}. Already present: {duplicates}{}",
            if unsupported_connectors.is_empty() {
                String::new()
            } else {
                localized_format!(
                    " · ignorés : {unsupported_connectors}",
                    " · Skipped: {unsupported_connectors}"
                )
            }
        );
    }

    fn open_reader(&mut self, chapter_id: String, directory: PathBuf) {
        match ReaderState::open(chapter_id.clone(), &directory) {
            Ok(mut state) if !state.is_empty() => {
                state.fit_mode = self.reader_fit_mode;
                state.reading_mode = self.reader_mode;
                state.direction = self.reader_direction;
                state.zoom = self.reader_zoom;
                state.double_page_cover_offset = self.reader_cover_offset;
                state.webtoon_gap_px = self.reader_webtoon_gap;
                if let Some(progress) = self.reader_progress.get(&chapter_id) {
                    state.go_to_page(progress.page);
                }
                self.reader = Some(state);
                self.section = 5;
            }
            _ => {
                self.status = text(
                    "Aucune page locale lisible dans ce chapitre",
                    "This chapter has no readable local pages",
                )
                .into()
            }
        }
    }

    fn poll_anilist(&mut self) {
        let received = self
            .anilist_auth
            .as_ref()
            .map(|session| session.receiver.try_recv());
        match received {
            Some(Ok(Ok(auth))) => {
                self.anilist = auth.config;
                self.anilist_viewer = Some(auth.viewer.clone());
                self.anilist_pending = false;
                self.anilist_waiting_for_browser = false;
                self.anilist_pending_url = None;
                self.anilist_auth = None;
                self.anilist_manual.clear();
                self.anilist_message = Some((
                    true,
                    localized_format!(
                        "Connecté à AniList en tant que {}",
                        "Connected to AniList as {}",
                        auth.viewer.name
                    ),
                ));
            }
            Some(Ok(Err(error))) => {
                self.anilist_pending = false;
                self.anilist_waiting_for_browser = false;
                self.anilist_pending_url = None;
                self.anilist_auth = None;
                self.anilist_message = Some((false, error));
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.anilist_pending = false;
                self.anilist_waiting_for_browser = false;
                self.anilist_pending_url = None;
                self.anilist_auth = None;
                self.anilist_message = Some((
                    false,
                    text(
                        "La connexion AniList s’est interrompue",
                        "The AniList connection ended unexpectedly",
                    )
                    .to_owned(),
                ));
            }
            _ => {}
        }
    }

    fn start_anilist_auth(
        &mut self,
        ctx: &egui::Context,
        receiver: Result<crate::anilist::AuthSession, String>,
    ) {
        match receiver {
            Ok(receiver) => {
                self.anilist_auth = Some(receiver);
                self.anilist_pending = true;
                self.anilist_message = None;
                ctx.request_repaint();
            }
            Err(error) => {
                self.anilist_waiting_for_browser = false;
                self.anilist_pending_url = None;
                self.anilist_message = Some((false, error));
            }
        }
    }

    fn connect_anilist(&mut self, ctx: &egui::Context) {
        let config = self.anilist.normalized();
        if let Err(error) = config.save() {
            self.anilist_message = Some((false, error));
            return;
        }
        self.anilist_pending_url = crate::anilist::authorize_url(&config).ok();
        let receiver = crate::anilist::spawn_oauth(config);
        if receiver.is_ok() {
            self.anilist_waiting_for_browser = true;
        }
        self.start_anilist_auth(ctx, receiver);
    }

    fn fetch_anilist_token(&mut self, ctx: &egui::Context) {
        let config = self.anilist.normalized();
        if let Err(error) = config.save() {
            self.anilist_message = Some((false, error));
            return;
        }
        match crate::anilist::implicit_authorize_url(&config) {
            Ok(url) => {
                self.anilist_pending_url = Some(url);
            }
            Err(error) => {
                self.anilist_message = Some((false, error));
                return;
            }
        }
        let receiver = crate::anilist::spawn_implicit(config);
        if receiver.is_ok() {
            self.anilist_waiting_for_browser = true;
        }
        self.start_anilist_auth(ctx, receiver);
    }

    fn submit_anilist_manual(&mut self, ctx: &egui::Context) {
        let config = self.anilist.normalized();
        let value = self.anilist_manual.clone();
        let receiver = crate::anilist::spawn_manual(config, value);
        self.anilist_waiting_for_browser = false;
        self.start_anilist_auth(ctx, receiver);
    }

    fn refresh_anilist(&mut self, ctx: &egui::Context) {
        let config = self.anilist.normalized();
        let token = config.access_token.clone();
        let receiver = crate::anilist::spawn_manual(config, token);
        self.anilist_waiting_for_browser = false;
        self.start_anilist_auth(ctx, receiver);
    }

    fn cancel_anilist(&mut self) {
        if let Some(session) = self.anilist_auth.take() {
            session.cancel();
        }
        self.anilist_pending = false;
        self.anilist_waiting_for_browser = false;
        self.anilist_pending_url = None;
        self.anilist_message = Some((
            true,
            text("Connexion AniList annulée", "AniList sign-in cancelled").to_owned(),
        ));
    }

    fn disconnect_anilist(&mut self) {
        self.anilist.access_token.clear();
        self.anilist_viewer = None;
        self.anilist_waiting_for_browser = false;
        self.anilist_pending_url = None;
        match self.anilist.save() {
            Ok(()) => {
                self.anilist_message = Some((
                    true,
                    text("Compte AniList déconnecté", "AniList account disconnected").to_owned(),
                ));
            }
            Err(error) => self.anilist_message = Some((false, error)),
        }
    }

    fn set_reader_fullscreen(&mut self, ctx: &egui::Context, enabled: bool) {
        self.reader_fullscreen = enabled;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(enabled));
        if enabled {
            self.reader_hide_toolbar = true;
            self.reader_toolbar_deadline = None;
            self.reader_fullscreen_hint_until = Some(Instant::now() + Duration::from_secs(3));
            self.queue_open = false;
            self.notifications_open = false;
            ctx.request_repaint_after(Duration::from_secs(3));
        } else {
            self.reader_hide_toolbar = false;
            self.reader_toolbar_deadline = None;
            self.reader_fullscreen_hint_until = None;
        }
    }

    fn dashboard(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(18.0))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let visuals = ui.visuals();
                        egui::Frame::none()
                            .fill(visuals.window_fill)
                            .stroke(visuals.widgets.noninteractive.bg_stroke)
                            .rounding(14.0)
                            .inner_margin(16.0)
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(
                                    RichText::new(text("Ma bibliothèque", "My library"))
                                        .size(27.0)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(localized_format!(
                                        "{} mangas suivis",
                                        "Following {} manga",
                                        self.bookmarks.len()
                                    ))
                                    .color(crate::theme::weak_text(ui.visuals())),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .button(text("Ouvrir la bibliothèque", "Open library"))
                                        .clicked()
                                    {
                                        self.section = 1;
                                    }
                                    self.check_favorites_button(
                                        ui,
                                        text("Vérifier les nouveautés", "Check for updates"),
                                    );
                                });
                            });

                        ui.add_space(12.0);
                        ui.heading(text("Derniers chapitres", "Latest chapters"));
                        if self.chapter_history.is_empty() {
                            dashboard_placeholder(
                                ui,
                                text("Aucune nouveauté affichée", "No updates to display"),
                                text(
                                    "Vérifie les mangas suivis pour actualiser cette rangée.",
                                    "Check followed manga to update this row.",
                                ),
                            );
                        } else {
                            let updates = self.chapter_history.clone();
                            dashboard_carousel_scroll(ui, "updates_row", |ui| {
                                for (series, chapter) in updates.iter().rev().take(20) {
                                    if dashboard_card_with_cover(
                                        ui,
                                        series_cover_uri(series).as_deref(),
                                        &series.title,
                                        chapter,
                                        text("Voir les chapitres", "View chapters"),
                                    )
                                    .clicked()
                                    {
                                        self.section = 1;
                                        self.select_series(series.clone());
                                        self.dismiss_notification(&series.url);
                                    }
                                }
                            });
                        }

                        self.discovery_carousel(ui, DiscoverySource::WeebCentral);
                        self.discovery_carousel(ui, DiscoverySource::MangaDex);
                    });
            });
    }

    fn discovery_carousel(&mut self, ui: &mut egui::Ui, source: DiscoverySource) {
        let row = &mut self.discoveries[source as usize];
        if row.take_initial_refresh(SystemTime::now()) {
            self.refresh_discovery(source);
        }
        let row = &self.discoveries[source as usize];
        let provider = source.provider();
        ui.add_space(12.0);
        let refresh_clicked = ui
            .horizontal_wrapped(|ui| {
                ui.heading(provider.label());
                discovery_refresh_button(ui, row.pending).clicked()
            })
            .inner;
        if let Some(error) = &row.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }

        let mut selected = None;
        if let Some(cache) = &row.cache {
            dashboard_carousel_scroll(ui, ("discover_row", provider.id()), |ui| {
                for series in cache.series.iter().take(DISCOVERY_CARD_LIMIT) {
                    if dashboard_card_with_cover(
                        ui,
                        series_cover_uri(series).as_deref(),
                        &series.title,
                        provider.label(),
                        text("Ouvrir", "Open"),
                    )
                    .clicked()
                    {
                        selected = Some(series.clone());
                    }
                }
            });
        } else if row.error.is_none() {
            ui.label(if row.pending {
                text(
                    "Chargement des mangas populaires…",
                    "Loading popular manga…",
                )
            } else {
                text(
                    "Actualise pour afficher une sélection de mangas.",
                    "Refresh to see a selection of manga.",
                )
            });
        }
        if refresh_clicked {
            self.refresh_discovery(source);
        }
        if let Some(series) = selected {
            self.section = 1;
            self.select_series(series);
        }
    }

    fn adjacent_local_chapters(&self, current_id: &str) -> [Option<(String, PathBuf)>; 2] {
        let Some(pos) = self
            .local_chapters
            .iter()
            .position(|(id, _, _, _, _)| id == current_id)
        else {
            return [None, None];
        };
        let current_series = &self.local_chapters[pos].1;
        let prev = self.local_chapters[..pos]
            .iter()
            .rev()
            .find(|(_, series, _, _, _)| series == current_series)
            .map(|(id, _, _, path, _)| (id.clone(), path.clone()));
        let next = self.local_chapters[pos + 1..]
            .iter()
            .find(|(_, series, _, _, _)| series == current_series)
            .map(|(id, _, _, path, _)| (id.clone(), path.clone()));
        [prev, next]
    }

    fn reader_view(&mut self, ctx: &egui::Context) {
        if self.reader_fullscreen {
            let now = Instant::now();
            let activity = ctx.input(|input| {
                input.pointer.delta() != Vec2::ZERO
                    || input.pointer.any_click()
                    || input.raw_scroll_delta != Vec2::ZERO
                    || input
                        .events
                        .iter()
                        .any(|event| matches!(event, egui::Event::Key { pressed: true, .. }))
            });
            if activity {
                if self.reader_hide_toolbar {
                    self.reader_hide_toolbar = false;
                    self.reader_toolbar_deadline = Some(now + Duration::from_millis(2500));
                } else if self.reader_toolbar_deadline.is_some() {
                    self.reader_toolbar_deadline = Some(now + Duration::from_millis(2500));
                }
                ctx.request_repaint_after(Duration::from_millis(2500));
            } else if self
                .reader_toolbar_deadline
                .is_some_and(|deadline| now >= deadline)
            {
                self.reader_hide_toolbar = true;
                self.reader_toolbar_deadline = None;
            }
        }
        let mut pending_chapter_open: Option<(String, PathBuf)> = None;
        let mut fullscreen_request: Option<bool> = None;
        let mut prefs_changed = false;
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(
                if self.reader_fullscreen {
                    if self.reader_hide_toolbar {
                        0.0
                    } else {
                        8.0
                    }
                } else if self.reader_hide_toolbar {
                    4.0
                } else {
                    14.0
                },
            ))
            .show(ctx, |ui| {
                let current_id = match self.reader.as_ref() {
                    Some(reader) => reader.chapter_id.clone(),
                    None => {
                        ui.label(text("Aucun chapitre ouvert.", "No chapter open."));
                        return;
                    }
                };
                let [prev_chapter, next_chapter] = self.adjacent_local_chapters(&current_id);
                let Some(reader) = self.reader.as_mut() else {
                    return;
                };

                if !ctx.wants_keyboard_input() {
                    let rtl = reader.direction == ReadingDirection::RightToLeft;
                    let (
                        right,
                        left,
                        space,
                        pg_dn,
                        back,
                        pg_up,
                        key_f,
                        key_f11,
                        key_h,
                        key_plus,
                        key_minus,
                        key_zero,
                        ctrl_scroll,
                    ) = ctx.input(|input| {
                        let ctrl = input.modifiers.ctrl || input.modifiers.command;
                        let scroll = if ctrl { input.raw_scroll_delta.y } else { 0.0 };
                        (
                            input.key_pressed(egui::Key::ArrowRight)
                                || input.key_pressed(egui::Key::D),
                            input.key_pressed(egui::Key::ArrowLeft)
                                || input.key_pressed(egui::Key::A),
                            input.key_pressed(egui::Key::Space),
                            input.key_pressed(egui::Key::PageDown),
                            input.key_pressed(egui::Key::Backspace),
                            input.key_pressed(egui::Key::PageUp),
                            input.key_pressed(egui::Key::F),
                            input.key_pressed(egui::Key::F11),
                            input.key_pressed(egui::Key::H),
                            input.key_pressed(egui::Key::Plus)
                                || input.key_pressed(egui::Key::Equals),
                            input.key_pressed(egui::Key::Minus),
                            input.key_pressed(egui::Key::Num0),
                            scroll,
                        )
                    });
                    if right {
                        if rtl {
                            reader.step_backward();
                        } else {
                            reader.step_forward();
                        }
                    } else if left {
                        if rtl {
                            reader.step_forward();
                        } else {
                            reader.step_backward();
                        }
                    } else if space || pg_dn {
                        reader.step_forward();
                    } else if back || pg_up {
                        reader.step_backward();
                    }
                    if key_f || key_f11 {
                        fullscreen_request = Some(!self.reader_fullscreen);
                    }
                    if key_h {
                        self.reader_hide_toolbar = !self.reader_hide_toolbar;
                        self.reader_toolbar_deadline = None;
                    }
                    if key_plus || ctrl_scroll > 0.0 {
                        reader.zoom = (reader.zoom + 0.1).clamp(0.25, 4.0);
                        self.reader_zoom = reader.zoom;
                        prefs_changed = true;
                    } else if key_minus || ctrl_scroll < 0.0 {
                        reader.zoom = (reader.zoom - 0.1).clamp(0.25, 4.0);
                        self.reader_zoom = reader.zoom;
                        prefs_changed = true;
                    } else if key_zero {
                        reader.zoom = 1.0;
                        self.reader_zoom = 1.0;
                        prefs_changed = true;
                    }
                }

                if self.reader_hide_toolbar {
                    if !self.reader_fullscreen {
                        ui.horizontal(|ui| {
                            if ui
                                .small_button(text("Afficher barre (H)", "Show bar (H)"))
                                .clicked()
                            {
                                self.reader_hide_toolbar = false;
                            }
                            ui.label(
                                RichText::new(format!(
                                    "{} · {} / {}",
                                    reader.display_name(),
                                    reader.current_page + 1,
                                    reader.page_count()
                                ))
                                .small(),
                            );
                        });
                    }
                } else {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button(text("Retour bibliothèque", "Back to library"))
                            .clicked()
                        {
                            if self.reader_fullscreen {
                                fullscreen_request = Some(false);
                            }
                            self.section = 1;
                        }
                        if let Some((prev_id, prev_path)) = prev_chapter {
                            if ui
                                .button("⏮")
                                .on_hover_text(text("Chapitre précédent", "Previous chapter"))
                                .clicked()
                            {
                                pending_chapter_open = Some((prev_id, prev_path));
                            }
                        }
                        if let Some((next_id, next_path)) = next_chapter {
                            if ui
                                .button("⏭")
                                .on_hover_text(text("Chapitre suivant", "Next chapter"))
                                .clicked()
                            {
                                pending_chapter_open = Some((next_id, next_path));
                            }
                        }
                        ui.label(
                            RichText::new(format!(
                                "{}  ·  page {} / {}",
                                reader.display_name(),
                                reader.current_page + 1,
                                reader.page_count()
                            ))
                            .strong(),
                        );
                        ui.separator();
                        if reader.page_count() > 1 {
                            let rtl = reader.direction == ReadingDirection::RightToLeft;
                            let max_page = reader.page_count();
                            // In right-to-left mode the progress handle starts on
                            // the right and moves left as pages advance.
                            let mut slider_page = if rtl {
                                max_page - reader.current_page
                            } else {
                                reader.current_page + 1
                            };
                            if ui
                                .add(
                                    egui::Slider::new(&mut slider_page, 1..=max_page)
                                        .show_value(false),
                                )
                                .changed()
                            {
                                let target = if rtl {
                                    max_page + 1 - slider_page
                                } else {
                                    slider_page
                                };
                                reader.go_to_page(target - 1);
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .button(if self.reader_fullscreen {
                                    text("Réduire", "Exit fullscreen")
                                } else {
                                    text("Plein écran", "Fullscreen")
                                })
                                .on_hover_text(text(
                                    "Plein écran (F / F11)",
                                    "Fullscreen (F / F11)",
                                ))
                                .clicked()
                            {
                                fullscreen_request = Some(!self.reader_fullscreen);
                            }
                            if ui
                                .button(text("Masquer", "Hide"))
                                .on_hover_text(text("Masquer la barre (H)", "Hide toolbar (H)"))
                                .clicked()
                            {
                                self.reader_hide_toolbar = true;
                                self.reader_toolbar_deadline = None;
                            }
                            if ui.button(text("Suivante", "Next")).clicked() {
                                reader.step_forward();
                            }
                            if ui.button(text("Précédente", "Prev")).clicked() {
                                reader.step_backward();
                            }
                            ui.separator();
                            let zoom_pct = (reader.zoom * 100.0).round() as i32;
                            if ui.small_button("+").clicked() {
                                reader.zoom = (reader.zoom + 0.1).clamp(0.25, 4.0);
                                self.reader_zoom = reader.zoom;
                                prefs_changed = true;
                            }
                            if ui
                                .small_button(format!("{zoom_pct}%"))
                                .on_hover_text(text("Réinitialiser zoom (0)", "Reset zoom (0)"))
                                .clicked()
                            {
                                reader.zoom = 1.0;
                                self.reader_zoom = 1.0;
                                prefs_changed = true;
                            }
                            if ui.small_button("-").clicked() {
                                reader.zoom = (reader.zoom - 0.1).clamp(0.25, 4.0);
                                self.reader_zoom = reader.zoom;
                                prefs_changed = true;
                            }
                            ui.separator();
                            for (mode, label) in [
                                (FitMode::Original, text("Originale", "Original")),
                                (FitMode::Height, text("Hauteur", "Height")),
                                (FitMode::Width, text("Largeur", "Width")),
                                (FitMode::Contain, text("Ajuster", "Fit")),
                            ] {
                                if ui
                                    .selectable_value(&mut reader.fit_mode, mode, label)
                                    .changed()
                                {
                                    self.reader_fit_mode = mode;
                                    prefs_changed = true;
                                }
                            }
                            ui.separator();
                            for (dir, label) in [
                                (ReadingDirection::RightToLeft, "RTL"),
                                (ReadingDirection::LeftToRight, "LTR"),
                            ] {
                                if ui
                                    .selectable_value(&mut reader.direction, dir, label)
                                    .changed()
                                {
                                    self.reader_direction = dir;
                                    prefs_changed = true;
                                }
                            }
                            ui.separator();
                            if reader.reading_mode == ReadingMode::DoublePage
                                && ui
                                    .checkbox(
                                        &mut reader.double_page_cover_offset,
                                        text("Couv.", "Cover"),
                                    )
                                    .on_hover_text(text(
                                        "Décaler la couverture (page 1 seule)",
                                        "Offset cover (page 1 alone)",
                                    ))
                                    .changed()
                            {
                                self.reader_cover_offset = reader.double_page_cover_offset;
                                prefs_changed = true;
                            }
                            for (mode, label) in [
                                (ReadingMode::Webtoon, "Webtoon"),
                                (ReadingMode::DoublePage, text("2 pages", "Double")),
                                (ReadingMode::SinglePage, text("1 page", "Single")),
                            ] {
                                if ui
                                    .selectable_value(&mut reader.reading_mode, mode, label)
                                    .changed()
                                {
                                    self.reader_mode = mode;
                                    prefs_changed = true;
                                }
                            }
                        });
                    });
                    ui.separator();
                }

                let fit_mode = reader.fit_mode;
                let reading_mode = reader.reading_mode;
                let zoom = reader.zoom;
                let webtoon_gap = reader.webtoon_gap_px;
                let visible_indices = reader.visible_page_indices();

                let mut active_uris = Vec::new();
                let mut load_page_image =
                    |target_ui: &mut egui::Ui, index: usize| -> Option<egui::Image<'static>> {
                        match reader.archive_page_at(index) {
                            Ok(Some((uri, bytes))) => {
                                active_uris.push(uri.clone());
                                Some(egui::Image::from_bytes(uri, bytes))
                            }
                            Ok(None) => reader.image_uri_at(index).map(egui::Image::from_uri),
                            Err(error) => {
                                target_ui.label(localized_format!(
                                    "Impossible d’ouvrir la page {} : {error}",
                                    "Could not open page {}: {error}",
                                    index + 1
                                ));
                                None
                            }
                        }
                    };

                match reading_mode {
                    ReadingMode::SinglePage => {
                        if let Some(&idx) = visible_indices.first() {
                            if let Some(page) = load_page_image(ui, idx) {
                                match fit_mode {
                                    FitMode::Contain => {
                                        if (zoom - 1.0).abs() <= 0.01 {
                                            ui.centered_and_justified(|ui| {
                                                ui.add(page.fit_to_fraction(Vec2::new(0.94, 0.94)));
                                            });
                                        } else {
                                            let target = ui.available_size() * 0.94 * zoom;
                                            egui::ScrollArea::both()
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.add(page.fit_to_exact_size(target));
                                                });
                                        }
                                    }
                                    FitMode::Width => {
                                        let width = ui.available_width() * zoom;
                                        egui::ScrollArea::both().auto_shrink([false, false]).show(
                                            ui,
                                            |ui| {
                                                ui.add(page.fit_to_exact_size(Vec2::new(
                                                    width,
                                                    f32::INFINITY,
                                                )));
                                            },
                                        );
                                    }
                                    FitMode::Height => {
                                        let height = ui.available_height() * zoom;
                                        egui::ScrollArea::both().auto_shrink([false, false]).show(
                                            ui,
                                            |ui| {
                                                ui.add(page.fit_to_exact_size(Vec2::new(
                                                    f32::INFINITY,
                                                    height,
                                                )));
                                            },
                                        );
                                    }
                                    FitMode::Original => {
                                        egui::ScrollArea::both().auto_shrink([false, false]).show(
                                            ui,
                                            |ui| {
                                                ui.add(page.fit_to_original_size(zoom));
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    ReadingMode::DoublePage => {
                        let images: Vec<_> = visible_indices
                            .iter()
                            .filter_map(|&idx| load_page_image(ui, idx))
                            .collect();
                        let count = images.len().max(1) as f32;
                        let avail = ui.available_size();
                        let cell_w = ((avail.x - 16.0) / count) * zoom;
                        let cell_h = avail.y * 0.94 * zoom;
                        egui::ScrollArea::both()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    // Pages must touch: no gap (which reads as a
                                    // separator line) between the two pages.
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    for img in images {
                                        ui.add(img.fit_to_exact_size(Vec2::new(cell_w, cell_h)));
                                    }
                                });
                            });
                    }
                    ReadingMode::Webtoon => {
                        let width = (ui.available_width() * 0.92 * zoom).max(120.0);
                        let mut first_visible_page = None;
                        let viewport_top = ui.clip_rect().top();
                        let viewport_bottom = ui.clip_rect().bottom();
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.vertical_centered(|ui| {
                                    for idx in visible_indices {
                                        if let Some(img) = load_page_image(ui, idx) {
                                            let resp = ui.add(img.fit_to_exact_size(Vec2::new(
                                                width,
                                                f32::INFINITY,
                                            )));
                                            if first_visible_page.is_none()
                                                && resp.rect.bottom() >= viewport_top
                                                && resp.rect.top() <= viewport_bottom
                                            {
                                                first_visible_page = Some(idx);
                                            }
                                            ui.add_space(webtoon_gap);
                                        }
                                    }
                                });
                            });
                        if let Some(visible_idx) = first_visible_page {
                            reader.current_page = visible_idx;
                        }
                    }
                }

                for old_uri in &self.reader_image_uris {
                    if !active_uris.contains(old_uri) {
                        ctx.forget_image(old_uri);
                    }
                }
                self.reader_image_uris = active_uris;

                let id = reader.chapter_id.clone();
                let progress = reader.progress();
                if self.reader_progress.get(&id) != Some(progress) {
                    self.reader_progress.update(id, progress);
                    // Webtoon scrolling can change the page every frame. Batch
                    // progress writes instead of rewriting the JSON each time.
                    let deadline = self
                        .progress_save_deadline
                        .get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
                    ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
                }
            });
        if let Some(enabled) = fullscreen_request {
            self.set_reader_fullscreen(ctx, enabled);
        }
        if let Some(until) = self.reader_fullscreen_hint_until {
            let now = Instant::now();
            if now < until {
                egui::Area::new(egui::Id::new("reader_fullscreen_hint"))
                    .anchor(egui::Align2::CENTER_TOP, [0.0, 16.0])
                    .show(ctx, |ui| {
                        egui::Frame::window(ui.style()).show(ui, |ui| {
                            ui.label(
                                RichText::new(text(
                                    "F / Échap : quitter le plein écran",
                                    "F / Esc: exit fullscreen",
                                ))
                                .strong(),
                            );
                        });
                    });
                ctx.request_repaint_after(until.saturating_duration_since(now));
            } else {
                self.reader_fullscreen_hint_until = None;
            }
        }
        if prefs_changed {
            let _ = self.persist_preferences();
        }
        if let Some((chap_id, chap_path)) = pending_chapter_open {
            self.open_reader(chap_id, chap_path);
        }
    }
}

fn missing_new_chapters<'a>(
    chapters: &'a [Chapter],
    provider: Provider,
    marker: &str,
) -> Vec<&'a Chapter> {
    let first_downloaded = chapters.iter().position(|chapter| chapter.downloaded);
    if marker.trim().is_empty() {
        // If this bookmark already has locally downloaded chapters, any newer
        // undownloaded chapters above the latest local one are missing.
        // Otherwise establish a baseline without false alerts.
        if let Some(idx) = first_downloaded {
            return chapters[..idx].iter().collect();
        }
        return Vec::new();
    }
    let marker = provider.chapter_marker(marker);
    let mut cutoff = chapters
        .iter()
        .position(|chapter| provider.chapter_marker(&chapter.url) == marker)
        .unwrap_or_else(|| chapters.len().min(1));
    if cutoff == 0 {
        if let Some(idx) = first_downloaded {
            cutoff = idx;
        }
    }
    chapters[..cutoff]
        .iter()
        .filter(|chapter| !chapter.downloaded)
        .collect()
}

fn missing_chapter_summary(missing: &[&Chapter]) -> String {
    match missing {
        [] => text("Aucun nouveau chapitre", "No new chapters").into(),
        [chapter] => chapter.title.clone(),
        _ => format!(
            "{}-{}",
            missing.last().unwrap().title,
            missing.first().unwrap().title
        ),
    }
}

fn update_series_notification(
    notifications: &mut Vec<(Series, String)>,
    series: &Series,
    detail: Option<String>,
) -> bool {
    let existing = notifications
        .iter()
        .find(|(existing, _)| existing.url == series.url)
        .map(|(existing, detail)| (existing.title.clone(), detail.clone()));
    let next = detail
        .as_ref()
        .map(|detail| (series.title.clone(), detail.clone()));
    if existing == next {
        return false;
    }
    notifications.retain(|(existing, _)| existing.url != series.url);
    if let Some(detail) = detail {
        notifications.push((series.clone(), detail));
    }
    true
}

type LocalChapter = (String, String, String, PathBuf, usize);

fn chapter_read_key(chapter: &Chapter) -> String {
    format!(
        "{}:{}",
        chapter.provider.id(),
        chapter.provider.chapter_marker(&chapter.url)
    )
}

/// Resolve a downloaded chapter to a `(progress key, local path)` pair that the
/// reader can open. The key matches the chapter list read state.
fn local_read_request(
    chapter: &Chapter,
    output_root: &Path,
    series_id: &str,
    series_title: &str,
) -> Option<(String, PathBuf)> {
    let chapter_id = chapter
        .url
        .parse::<Url>()
        .ok()
        .and_then(|url| chapter.provider.chapter_id_from_url(&url))
        .unwrap_or_else(|| chapter.url.clone());
    crate::archive::find_downloaded_chapter(
        output_root,
        chapter.provider.id(),
        series_id,
        series_title,
        &chapter.title,
        &chapter_id,
    )
    .map(|path| (chapter_read_key(chapter), path))
}

fn normalized_title(title: &str) -> String {
    title
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
fn set_chapter_read(
    progress: &mut ProgressStore,
    chapter: &Chapter,
    series_title: &str,
    local_chapters: &[LocalChapter],
    read: bool,
) {
    progress.set_read(chapter_read_key(chapter), read);
    let normalized_series = normalized_title(series_title);
    let normalized_chapter = normalized_title(&chapter.title);
    for (id, _, _, _, _) in local_chapters
        .iter()
        .filter(|(_, local_series, local_title, ..)| {
            normalized_title(local_series) == normalized_series
                && normalized_title(local_title) == normalized_chapter
        })
    {
        progress.set_read(id.clone(), read);
    }
}

#[cfg(test)]
fn resume_chapters(chapters: &[LocalChapter], progress: &ProgressStore) -> Vec<LocalChapter> {
    fn number(title: &str) -> f64 {
        title
            .split_whitespace()
            .find_map(|token| {
                token
                    .trim_matches(|c: char| !c.is_ascii_digit() && c != '.')
                    .trim_matches('.')
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
            })
            .unwrap_or(f64::INFINITY)
    }
    let mut unread: Vec<_> = chapters
        .iter()
        .filter(|(id, _, _, _, pages)| *pages > 0 && !progress.is_read(id))
        .collect();
    unread.sort_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then_with(|| number(&a.2).total_cmp(&number(&b.2)))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    unread.dedup_by(|a, b| a.1.to_lowercase() == b.1.to_lowercase());
    unread.into_iter().cloned().collect()
}

fn collect_local_chapters_cached(
    root: &Path,
    cache: &Mutex<LocalChapterCache>,
) -> Vec<LocalChapter> {
    fn walk(
        directory: &Path,
        depth: usize,
        segments: &mut Vec<String>,
        chapters: &mut Vec<LocalChapter>,
        cache: &Mutex<LocalChapterCache>,
    ) {
        if directory.is_file() {
            if depth > 0 {
                let id = segments.join("/");
                let meta = std::fs::metadata(directory).ok();
                let cached_count = meta.as_ref().and_then(|m| {
                    let key = (m.len(), m.modified().ok());
                    cache
                        .lock()
                        .unwrap()
                        .get(directory)
                        .filter(|entry| entry.0 == key.0 && entry.1 == key.1)
                        .map(|entry| entry.2)
                });
                let page_count = cached_count.or_else(|| {
                    ReaderState::open(id.clone(), directory)
                        .ok()
                        .filter(|state| !state.is_empty())
                        .map(|state| {
                            let count = state.page_count();
                            if let Some(m) = meta.as_ref() {
                                cache.lock().unwrap().insert(
                                    directory.to_path_buf(),
                                    (m.len(), m.modified().ok(), count),
                                );
                            }
                            count
                        })
                });
                if let Some(count) = page_count.filter(|&count| count > 0) {
                    let series = if segments.len() >= 2 {
                        segments[0].clone()
                    } else {
                        text("Téléchargements", "Downloads").to_owned()
                    };
                    let chapter = segments.last().cloned().unwrap_or_default();
                    chapters.push((id, series, chapter, directory.to_path_buf(), count));
                }
            }
            return;
        }

        let children = if depth < 3 {
            std::fs::read_dir(directory)
                .ok()
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .filter_map(|entry| {
                            let path = entry.path();
                            let is_archive = path.is_file()
                                && path
                                    .extension()
                                    .is_some_and(|ext| ext.eq_ignore_ascii_case("cbz"));
                            if !path.is_dir() && !is_archive {
                                return None;
                            }
                            if path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| name.starts_with('.'))
                            {
                                return None;
                            }
                            let name = if is_archive {
                                let folder = path.with_extension("");
                                if folder.is_dir() {
                                    return None;
                                }
                                path.file_stem()
                            } else {
                                path.file_name()
                            }
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default();
                            Some((name, path))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        // Only treat a directory as a leaf chapter when it has no nested
        // chapter folders or CBZ archives (e.g. avoid stopping on `cover.jpg`
        // inside a Kavita series folder such as `After God`).
        if depth > 0 && children.is_empty() && !directory.join(".in-progress").exists() {
            let id = segments.join("/");
            if let Ok(state) = ReaderState::open(id.clone(), directory) {
                if !state.is_empty() {
                    let series = if segments.len() >= 2 {
                        segments[0].clone()
                    } else {
                        text("Téléchargements", "Downloads").to_owned()
                    };
                    let chapter = segments.last().cloned().unwrap_or_default();
                    chapters.push((
                        id,
                        series,
                        chapter,
                        directory.to_path_buf(),
                        state.page_count(),
                    ));
                    return;
                }
            }
        }
        if depth >= 3 {
            return;
        }
        for (name, path) in children {
            segments.push(name);
            walk(&path, depth + 1, segments, chapters, cache);
            segments.pop();
        }
    }

    let mut chapters = Vec::new();
    walk(root, 0, &mut Vec::new(), &mut chapters, cache);
    chapters.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.2.cmp(&right.2)));
    chapters
}

#[cfg(test)]
fn collect_local_chapters(root: &Path) -> Vec<LocalChapter> {
    collect_local_chapters_cached(root, &Mutex::new(HashMap::new()))
}

fn dashboard_card_row<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    ui.horizontal_top(add_contents)
}

fn dashboard_carousel_scroll(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::scroll_area::ScrollAreaOutput<()> {
    ui.scope(|ui| {
        ui.style_mut().always_scroll_the_only_direction = true;
        ui.visuals_mut().clip_rect_margin = CAROUSEL_CLIP_MARGIN;
        egui::ScrollArea::horizontal()
            .id_salt(id_salt)
            .show(ui, |ui| {
                apply_scroll_boost(ui, Vec2::splat(CAROUSEL_SCROLL_MULTIPLIER));
                dashboard_card_row(ui, add_contents);
            })
    })
    .inner
}

fn apply_scroll_boost(ui: &mut egui::Ui, multiplier: Vec2) {
    if !ui.rect_contains_pointer(ui.clip_rect()) {
        return;
    }
    ui.ctx().input_mut(|input| {
        if !input.modifiers.ctrl && !input.modifiers.command {
            input.smooth_scroll_delta.x *= multiplier.x;
            input.smooth_scroll_delta.y *= multiplier.y;
        }
    });
}

fn apply_settings_scroll_boost(ui: &mut egui::Ui) {
    apply_scroll_boost(ui, Vec2::new(1.0, SETTINGS_SCROLL_MULTIPLIER));
}

fn discovery_refresh_button(ui: &mut egui::Ui, pending: bool) -> egui::Response {
    let response = ui.add_enabled(!pending, egui::Button::new("").min_size(Vec2::splat(27.0)));
    let label = if pending {
        text("Actualisation…", "Refreshing…")
    } else {
        text("Actualiser", "Refresh")
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, !pending, label));
    if ui.is_rect_visible(response.rect) {
        let rotation = if pending {
            ui.ctx().request_repaint();
            ui.input(|input| (input.time % 0.9) as f32 / 0.9) * std::f32::consts::TAU
        } else {
            0.0
        };
        let center = response.rect.center();
        let end_angle = rotation + 5.0;
        let points = (0..=16)
            .map(|step| {
                let angle = rotation + step as f32 * 5.0 / 16.0;
                center + Vec2::angled(angle) * 6.0
            })
            .collect();
        let tip = center + Vec2::angled(end_angle) * 6.0;
        let tail = tip - Vec2::angled(end_angle + std::f32::consts::FRAC_PI_2) * 3.5;
        let wing = Vec2::angled(end_angle) * 2.5;
        let stroke = Stroke::new(1.5_f32, ui.style().interact(&response).fg_stroke.color);
        ui.painter().add(egui::Shape::line(points, stroke));
        ui.painter().line_segment([tail + wing, tip], stroke);
        ui.painter().line_segment([tail - wing, tip], stroke);
    }
    if pending {
        response.on_disabled_hover_text(label)
    } else {
        response.on_hover_text(label)
    }
}

fn search_input(ui: &mut egui::Ui, query: &mut String) -> egui::Response {
    ui.add_enabled_ui(true, |ui| {
        ui.add(
            egui::TextEdit::singleline(query)
                .id_salt("connector-query")
                .hint_text(text("Rechercher un manga…", "Search for manga…"))
                .desired_width(f32::INFINITY)
                .margin(Vec2::new(10.0, 8.0)),
        )
    })
    .inner
    .on_hover_text(text(
        "Saisis un titre, puis appuie sur Entrée pour rechercher",
        "Enter a title, then press Enter to search",
    ))
}

fn search_submitted_by_keyboard(input: &egui::Response) -> bool {
    input.lost_focus() && input.ctx.input(|keys| keys.key_pressed(egui::Key::Enter))
}

#[cfg(test)]
fn dashboard_card(ui: &mut egui::Ui, title: &str, subtitle: &str, action: &str) -> egui::Response {
    dashboard_card_with_cover(ui, None, title, subtitle, action)
}

fn dashboard_card_with_cover(
    ui: &mut egui::Ui,
    cover_uri: Option<&str>,
    title: &str,
    subtitle: &str,
    action: &str,
) -> egui::Response {
    let accent_colors = [
        Color32::from_rgb(112, 137, 255),
        Color32::from_rgb(181, 120, 239),
        Color32::from_rgb(72, 179, 157),
        Color32::from_rgb(236, 157, 91),
        Color32::from_rgb(229, 113, 143),
    ];
    let hash = title.bytes().fold(2_166_136_261_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    let accent = accent_colors[hash as usize % accent_colors.len()];
    let monogram = title
        .chars()
        .find(|character| character.is_alphanumeric())
        .map(|character| character.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    let response = egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .rounding(13.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(232.0);
            ui.set_min_height(82.0);
            ui.horizontal(|ui| {
                let (cover_rect, _) =
                    ui.allocate_exact_size(Vec2::new(54.0, 76.0), egui::Sense::hover());
                if let Some(uri) = cover_uri {
                    // The image widget loads its texture before checking for clipping.
                    if ui.is_rect_visible(cover_rect) {
                        ui.painter()
                            .rect_filled(cover_rect, 7.0, ui.visuals().extreme_bg_color);
                        ui.put(
                            cover_rect,
                            egui::Image::new(uri.to_owned())
                                .fit_to_exact_size(Vec2::new(54.0, 76.0))
                                .rounding(7.0)
                                .sense(egui::Sense::hover()),
                        );
                    }
                } else {
                    ui.painter()
                        .rect_filled(cover_rect, 7.0, accent.gamma_multiply(0.22));
                    ui.painter().rect_stroke(
                        cover_rect,
                        7.0,
                        Stroke::new(1.0_f32, accent.gamma_multiply(0.55)),
                    );
                    ui.painter().text(
                        cover_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        monogram,
                        egui::FontId::proportional(20.0),
                        accent,
                    );
                }
                ui.vertical(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(title)
                                .strong()
                                .color(ui.visuals().text_color()),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(title);
                    ui.add(
                        egui::Label::new(
                            RichText::new(subtitle)
                                .small()
                                .color(crate::theme::weak_text(ui.visuals())),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(subtitle);
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(action)
                                .small()
                                .color(ui.visuals().hyperlink_color),
                        )
                        .selectable(false),
                    );
                });
            });
        });
    response.response.interact(egui::Sense::click())
}
fn dashboard_placeholder(ui: &mut egui::Ui, title: &str, body: &str) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().faint_bg_color)
        .rounding(10.0)
        .inner_margin(14.0)
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new(title).strong());
                ui.label(RichText::new(body).color(crate::theme::weak_text(ui.visuals())));
            });
        });
}
#[derive(Serialize, Deserialize)]
struct DiscoveryCache {
    fetched_at: SystemTime,
    series: Vec<Series>,
}

#[derive(Default)]
struct DiscoveryRow {
    cache: Option<DiscoveryCache>,
    pending: bool,
    checked_on_open: bool,
    error: Option<String>,
}

impl DiscoveryRow {
    fn load(path: &Path) -> Self {
        let cache = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DiscoveryCache>(&bytes).ok())
            .filter(|cache| !cache.series.is_empty());
        Self {
            cache,
            ..Self::default()
        }
    }

    fn take_initial_refresh(&mut self, now: SystemTime) -> bool {
        if self.checked_on_open {
            return false;
        }
        self.checked_on_open = true;
        let fetched_at = self.cache.as_ref().map(|cache| cache.fetched_at);
        remaining_discovery_cache_ttl(fetched_at, now).is_zero()
    }

    fn finish(&mut self, result: Result<Vec<Series>, String>, path: &Path) {
        self.pending = false;
        self.error = match result {
            Ok(series) if !series.is_empty() => {
                let cache = DiscoveryCache {
                    fetched_at: SystemTime::now(),
                    series,
                };
                let error = cache.save(path).err().map(|error| {
                    localized_format!(
                        "Impossible d’enregistrer le catalogue : {error}",
                        "Could not save the catalog: {error}"
                    )
                });
                self.cache = Some(cache);
                error
            }
            Ok(_) => Some(
                text(
                    "Le connecteur n’a renvoyé aucun manga",
                    "The connector returned no manga",
                )
                .into(),
            ),
            Err(error) => Some(error),
        };
    }
}

impl DiscoveryCache {
    fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_cache_json(path, self)
    }
}

fn write_cache_json(path: &Path, value: &(impl Serialize + ?Sized)) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    crate::theme::write_config_file(path, &bytes)?;
    Ok(())
}

fn write_pretty_json(path: &Path, value: &(impl Serialize + ?Sized)) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    crate::theme::write_config_file(path, &bytes)?;
    Ok(())
}

fn notifications_path() -> PathBuf {
    data_path().with_file_name("new-chapters.json")
}

fn pending_notifications_path() -> PathBuf {
    data_path().with_file_name("pending-chapters.json")
}

fn load_notifications(path: &Path) -> Vec<(Series, String)> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .and_then(|entries| decode_saved_series(entries, "/0/provider").ok())
        .map(|(notifications, _)| notifications)
        .unwrap_or_default()
}

/// Loads the pending notification list. On the first run after the history
/// split, `pending-chapters.json` does not exist yet: seed it from the existing
/// history so no undownloaded release is forgotten.
fn load_pending_notifications(path: &Path, history: &[(Series, String)]) -> Vec<(Series, String)> {
    if path.exists() {
        load_notifications(path)
    } else {
        history.to_vec()
    }
}

fn retain_followed_notifications(notices: &mut Vec<(Series, String)>, bookmarks: &[Series]) {
    let followed: std::collections::HashSet<_> =
        bookmarks.iter().map(|series| series.url.as_str()).collect();
    notices.retain(|(series, _)| followed.contains(series.url.as_str()));
}

fn cap_notifications(notifications: &mut Vec<(Series, String)>) -> bool {
    if notifications.len() > NOTIFICATION_HISTORY_LIMIT {
        let excess = notifications.len() - NOTIFICATION_HISTORY_LIMIT;
        notifications.drain(..excess);
        true
    } else {
        false
    }
}

fn save_notifications(path: &Path, notifications: &[(Series, String)]) -> anyhow::Result<()> {
    let start = notifications
        .len()
        .saturating_sub(NOTIFICATION_HISTORY_LIMIT);
    write_pretty_json(path, &notifications[start..])
}

fn save_pending_notifications(
    path: &Path,
    notifications: &[(Series, String)],
) -> anyhow::Result<()> {
    save_notifications(path, notifications)
}

fn notifications_state_path() -> PathBuf {
    data_path().with_file_name("notifications-state.json")
}

fn load_notifications_unread(path: &Path, has_notifications: bool) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<bool>(&bytes).ok())
        .unwrap_or(has_notifications)
}

fn save_notifications_unread(path: &Path, unread: bool) -> anyhow::Result<()> {
    write_cache_json(path, &unread)
}

fn last_scan_path() -> PathBuf {
    data_path().with_file_name("last-chapter-check.json")
}

fn load_last_scan(path: &Path) -> Option<SystemTime> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn save_last_scan(path: &Path, checked_at: Option<SystemTime>) -> anyhow::Result<()> {
    write_cache_json(path, &checked_at)
}

fn progress_path() -> PathBuf {
    app_data_root().join("reading-progress.json")
}
fn pack_color(value: Color32) -> u32 {
    ((value.r() as u32) << 16) | ((value.g() as u32) << 8) | (value.b() as u32)
}

fn is_error_status(status: &str) -> bool {
    [
        "Impossible",
        "Could not",
        "Indique",
        "Enter ",
        "Le chemin",
        "The selected path",
        "Dossier de téléchargement indisponible",
        "Download directory unavailable",
        "Échec",
        "Download failed",
        "L’emplacement",
        "The bookmarks location",
        "Choisis",
        "Choose ",
        "Fichier HakuNeko invalide",
        "Invalid HakuNeko file",
        "Le connecteur",
        "The connector",
        "Aucune page locale",
        "This chapter has no readable local pages",
        "Rate limit",
        "Erreur HTTP",
        "HTTP error",
        "Délai d’attente",
        "The network request timed out",
        "Import du thème",
        "Export du thème",
    ]
    .iter()
    .any(|prefix| status.starts_with(prefix))
}

impl App {
    fn complete_setup(&mut self) -> Result<(), String> {
        let Some(chosen) = normalize_directory_input(&self.download_directory) else {
            return Err(text(
                "Veuillez choisir un dossier pour vos mangas.",
                "Please choose a folder for your manga.",
            )
            .to_owned());
        };
        self.apply_download_directory(chosen)?;
        self.setup_completed = true;
        self.needs_setup = false;
        self.setup_error = None;
        self.cbz.store(self.export_cbz, Ordering::Relaxed);
        *self.mangadex_language.lock().unwrap() = self.mangadex_language_choice.clone();
        self.persist_preferences()?;
        let _ = self.theme_config.save();
        self.status = text("Prêt", "Ready").to_owned();
        Ok(())
    }

    fn setup_wizard_view(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(24.0))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
                    egui::Frame::group(ui.style())
                        .fill(ui.visuals().window_fill)
                        .rounding(14.0)
                        .inner_margin(24.0)
                        .show(ui, |ui| {
                            ui.set_max_width(540.0);
                            ui.label(
                                RichText::new(text(
                                    "Bienvenue dans RustyNeko",
                                    "Welcome to RustyNeko",
                                ))
                                .size(24.0)
                                .strong(),
                            );
                            ui.label(
                                RichText::new(text(
                                    "Choisissez où stocker vos mangas avant de commencer.",
                                    "Choose where to store your manga before getting started.",
                                ))
                                .color(crate::theme::weak_text(ui.visuals())),
                            );
                            ui.add_space(16.0);
                            ui.separator();
                            ui.add_space(10.0);

                            self.language_setting(ui);
                            ui.add_space(10.0);

                            ui.label(
                                RichText::new(text("Dossier des mangas", "Manga folder")).strong(),
                            );
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.download_directory)
                                        .desired_width(340.0)
                                        .hint_text(text(
                                            "Ex : D:\\Mangas ou ~/Mangas",
                                            "e.g. D:\\Manga or ~/Manga",
                                        )),
                                );
                                if ui.button(text("Parcourir…", "Browse…")).clicked() {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .set_title(text(
                                            "Choisir le dossier des mangas",
                                            "Choose your manga folder",
                                        ))
                                        .pick_folder()
                                    {
                                        self.download_directory = path.display().to_string();
                                        self.setup_error = None;
                                    }
                                }
                            });
                            if ui
                                .small_button(text(
                                    "Suggérer le dossier par défaut",
                                    "Suggest default folder",
                                ))
                                .clicked()
                            {
                                self.download_directory =
                                    default_download_directory().display().to_string();
                                self.setup_error = None;
                            }

                            ui.add_space(10.0);
                            ui.checkbox(
                                &mut self.export_cbz,
                                text(
                                    "Créer une archive CBZ après le téléchargement",
                                    "Create a CBZ archive after downloading",
                                ),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let current_label = match self.mangadex_language_choice.as_str() {
                                    "fr" => text("Français (fr)", "French (fr)"),
                                    "all" => text("Toutes les langues", "All languages"),
                                    _ => text("Anglais (en)", "English (en)"),
                                };
                                egui::ComboBox::from_label(text(
                                    "Langue des chapitres MangaDex",
                                    "MangaDex chapter language",
                                ))
                                .selected_text(current_label)
                                .show_ui(ui, |ui| {
                                    for (code, label) in [
                                        ("en", text("Anglais (en)", "English (en)")),
                                        ("fr", text("Français (fr)", "French (fr)")),
                                        ("all", text("Toutes les langues", "All languages")),
                                    ] {
                                        ui.selectable_value(
                                            &mut self.mangadex_language_choice,
                                            code.to_owned(),
                                            label,
                                        );
                                    }
                                });
                            });
                            ui.add_space(6.0);
                            let custom_colors = self.theme_config.custom.clone();
                            let selected_accent =
                                ThemeColors::color(self.theme_config.colors().accent);
                            let mut picked_theme = None;
                            ui.horizontal(|ui| {
                                let (swatch, _) =
                                    ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
                                ui.painter().rect_filled(swatch, 3.0, selected_accent);
                                egui::ComboBox::from_label(text("Thème", "Theme"))
                                    .selected_text(self.theme_config.choice.label())
                                    .show_ui(ui, |ui| {
                                        for choice in ThemeChoice::ALL {
                                            // Custom palettes are configured after setup.
                                            if choice == ThemeChoice::Custom {
                                                continue;
                                            }
                                            let accent = ThemeColors::color(
                                                choice.colors(&custom_colors).accent,
                                            );
                                            let selected = self.theme_config.choice == choice;
                                            ui.horizontal(|ui| {
                                                let (dot, _) = ui.allocate_exact_size(
                                                    Vec2::splat(10.0),
                                                    egui::Sense::hover(),
                                                );
                                                ui.painter().rect_filled(dot, 2.0, accent);
                                                if ui
                                                    .selectable_label(selected, choice.label())
                                                    .clicked()
                                                {
                                                    picked_theme = Some(choice);
                                                }
                                            });
                                        }
                                    });
                            });
                            if let Some(choice) = picked_theme {
                                self.theme_config.choice = choice;
                                self.theme_config.apply(ctx);
                            }

                            if let Some(error) = &self.setup_error {
                                ui.add_space(8.0);
                                ui.colored_label(ui.visuals().error_fg_color, error);
                            }

                            ui.add_space(16.0);
                            let can_finish =
                                normalize_directory_input(&self.download_directory).is_some();
                            if ui
                                .add_enabled(
                                    can_finish,
                                    egui::Button::new(
                                        RichText::new(text("Commencer", "Finish setup")).strong(),
                                    )
                                    .min_size(Vec2::new(180.0, 34.0)),
                                )
                                .clicked()
                            {
                                if let Err(error) = self.complete_setup() {
                                    self.setup_error = Some(error);
                                }
                            }
                        });
                });
            });
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.needs_setup {
            return;
        }
        if self.theme_save_deadline.take().is_some() {
            let _ = self.theme_config.save();
        }
        if self.progress_save_deadline.take().is_some() {
            let _ = self.reader_progress.save(&self.progress_path);
        }
        self.sync_pending_settings();
    }

    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let expected_bg = ThemeColors::color(self.theme_config.colors().background);
        if ctx.style().visuals.panel_fill != expected_bg {
            self.theme_config.apply(ctx);
        }
        set_language(*self.language.lock().unwrap());
        if self.needs_setup {
            self.setup_wizard_view(ctx);
            return;
        }
        self.poll();
        self.poll_anilist();
        if self.anilist_pending {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        if let Some(deadline) = self.theme_save_deadline {
            let now = Instant::now();
            if now >= deadline {
                self.theme_save_deadline = None;
                if let Err(error) = self.theme_config.save() {
                    self.status = localized_format!(
                        "Impossible d’enregistrer le thème : {error}",
                        "Could not save the theme: {error}"
                    );
                }
            } else {
                ctx.request_repaint_after(deadline.saturating_duration_since(now));
            }
        }
        if let Some(deadline) = self.progress_save_deadline {
            let now = Instant::now();
            if now >= deadline {
                self.progress_save_deadline = None;
                let _ = self.reader_progress.save(&self.progress_path);
            } else {
                ctx.request_repaint_after(deadline.saturating_duration_since(now));
            }
        }
        if self.auto_scan_enabled && Instant::now() >= self.next_scan {
            self.check_favorites();
        }
        if ctx.input(|input| input.viewport().minimized == Some(true)) {
            if self.auto_scan_enabled {
                ctx.request_repaint_after(self.next_scan.saturating_duration_since(Instant::now()));
            }
            return;
        }
        let previous_section = self.section;
        if self.section != 5 && self.reader_fullscreen {
            self.set_reader_fullscreen(ctx, false);
        }
        let reader_fullscreen = self.section == 5 && self.reader_fullscreen;
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            if self.queue_open {
                self.queue_open = false;
            } else if self.reader_fullscreen {
                self.set_reader_fullscreen(ctx, false);
            } else if self.section == 5 {
                self.section = 1;
            } else if self.section != 0 {
                self.section = 0;
            }
        }
        let mut header_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(ctx.screen_rect().width(), 0.0));
        if !reader_fullscreen {
            let header = egui::TopBottomPanel::top("header")
                .frame(
                    egui::Frame::default()
                        .fill(ctx.style().visuals.window_fill)
                        .inner_margin(egui::Margin::symmetric(14.0, 6.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("RustyNeko").size(21.0).strong());
                        ui.add_space(12.0);
                        ui.separator();
                        self.navigation(ui);
                        if self.busy {
                            ui.spinner();
                        }
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            self.notification_button(ui);
                            let last_check = self
                                .last_scan_at
                                .map(|checked_at| {
                                    chrono::DateTime::<chrono::Local>::from(checked_at)
                                        .format("%d/%m/%Y %H:%M")
                                        .to_string()
                                })
                                .unwrap_or_else(|| text("Jamais", "Never").into());
                            ui.label(
                                RichText::new(last_check)
                                    .small()
                                    .color(crate::theme::weak_text(ui.visuals())),
                            )
                            .on_hover_text(text(
                                "Date du dernier contrôle terminé",
                                "Date of the last completed check",
                            ));
                            self.check_favorites_button(ui, text("Vérifier", "Check"));
                            if ui
                                .add_enabled(
                                    self.verified_this_session
                                        && self.scan_pending == 0
                                        && !self.new_chapters.is_empty(),
                                    egui::Button::new(text("Tout télécharger", "Download all")),
                                )
                                .on_hover_text(text(
                                    "Télécharger tous les nouveaux chapitres détectés",
                                    "Download all newly detected chapters",
                                ))
                                .clicked()
                            {
                                self.download_all_new_chapters();
                            }
                        });
                    });
                });
            header_rect = header.response.rect;
        }
        if previous_section == 4 && self.section != 4 {
            self.sync_pending_settings();
        }
        if previous_section == 5 && self.section != 5 {
            self.progress_save_deadline = None;
            let _ = self.reader_progress.save(&self.progress_path);
        }
        if self.notifications_open {
            let mut open = true;
            egui::Window::new(text("Nouveaux chapitres", "New chapters"))
                .anchor(egui::Align2::RIGHT_TOP, [-65.0, header_rect.bottom() + 6.0])
                .default_width(345.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    if self.scan_pending > 0 {
                        ui.label(localized_format!(
                            "{} manga(s) à vérifier",
                            "Manga left to check: {}",
                            self.scan_pending
                        ));
                    }
                    if self.scan_errors > 0 {
                        ui.label(localized_format!(
                            "{} source(s) ou série(s) inaccessible(s)",
                            "Unavailable sources or series: {}",
                            self.scan_errors
                        ));
                    }
                    if self.new_chapters.is_empty() && self.scan_pending == 0 {
                        ui.label(text(
                            "Aucune nouveauté manquante détectée.",
                            "No new missing chapters found.",
                        ));
                    }
                    egui::ScrollArea::vertical()
                        .max_height(280.0)
                        .show(ui, |ui| {
                            for (series, detail) in self.new_chapters.clone().into_iter().rev() {
                                if ui.button(format!("{} - {detail}", series.title)).clicked() {
                                    self.section = 1;
                                    self.select_series(series.clone());
                                    self.only_missing = true;
                                    self.dismiss_notification(&series.url);
                                    self.notifications_open = false;
                                }
                            }
                        });
                });
            self.notifications_open &= open;
        }
        let pane_progress = ctx.animate_bool(egui::Id::new("download_drawer"), self.queue_open);
        if pane_progress > 0.0 {
            let screen = ctx.screen_rect();
            let top = header_rect.bottom() + 8.0;
            let mut close_queue = false;
            let mut clear_queue = false;
            let mut retry_failed_all = false;
            let mut cancel_urls: Vec<String> = Vec::new();
            let mut retry_urls: Vec<String> = Vec::new();
            let mut open_folder_path: Option<PathBuf> = None;
            let mut open_reader_path: Option<(String, PathBuf)> = None;
            let has_failed = self
                .queue
                .iter()
                .any(|entry| matches!(entry.state, DownloadState::Failed(_)));
            let is_paused = self.queue_paused.load(Ordering::Relaxed);
            let drawer_area = egui::Area::new(egui::Id::new("download_queue"))
                .order(egui::Order::Foreground)
                .constrain(false)
                .fixed_pos(egui::pos2(screen.right() - 320.0 * pane_progress, top))
                .show(ctx, |ui| {
                    egui::Frame::window(ui.style()).show(ui, |ui| {
                        let drawer_height =
                            ((screen.bottom() - top - 36.0) * 0.78).clamp(320.0, 520.0);
                        ui.set_width(296.0);
                        ui.set_min_height(drawer_height);
                        ui.set_max_height(drawer_height);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(text("Téléchargements", "Downloads"))
                                    .size(16.0)
                                    .strong(),
                            );
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                close_queue = ui.button("X").clicked();
                                clear_queue = ui
                                    .add_enabled(
                                        !self.queue.is_empty(),
                                        egui::Button::new(text("Vider", "Clear")),
                                    )
                                    .clicked();
                                if ui
                                    .button(if is_paused {
                                        text("Reprendre", "Resume")
                                    } else {
                                        text("Pause", "Pause")
                                    })
                                    .clicked()
                                {
                                    self.queue_paused.store(!is_paused, Ordering::Relaxed);
                                }
                            });
                        });
                        if has_failed {
                            ui.horizontal(|ui| {
                                if ui
                                    .small_button(text("Réessayer les échecs", "Retry failed"))
                                    .clicked()
                                {
                                    retry_failed_all = true;
                                }
                            });
                        }
                        if is_paused {
                            ui.label(
                                RichText::new(text("File en pause", "Queue paused"))
                                    .small()
                                    .color(Color32::from_rgb(241, 190, 104)),
                            );
                        }
                        ui.separator();
                        if self.queue.is_empty() {
                            ui.label(text("La file est vide.", "The queue is empty."));
                        }
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for entry in &self.queue {
                                ui.group(|ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(&entry.title).strong());
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| match &entry.state {
                                                DownloadState::Queued => {
                                                    if ui
                                                        .small_button(text("Annuler", "Cancel"))
                                                        .clicked()
                                                    {
                                                        cancel_urls.push(entry.url.clone());
                                                    }
                                                }
                                                DownloadState::Failed(_) => {
                                                    if entry.job.is_some()
                                                        && ui
                                                            .small_button(text(
                                                                "Réessayer",
                                                                "Retry",
                                                            ))
                                                            .clicked()
                                                    {
                                                        retry_urls.push(entry.url.clone());
                                                    }
                                                }
                                                DownloadState::Complete(path) => {
                                                    if ui
                                                        .small_button(text("Lire", "Read"))
                                                        .clicked()
                                                    {
                                                        let read_id = entry
                                                            .job
                                                            .as_ref()
                                                            .map(|job| {
                                                                format!(
                                                                    "{}:{}",
                                                                    job.provider.id(),
                                                                    job.provider
                                                                        .chapter_marker(&entry.url)
                                                                )
                                                            })
                                                            .unwrap_or_else(|| entry.url.clone());
                                                        open_reader_path =
                                                            Some((read_id, path.clone()));
                                                    }
                                                    if ui
                                                        .small_button(text("Dossier", "Folder"))
                                                        .clicked()
                                                    {
                                                        let folder = path
                                                            .parent()
                                                            .unwrap_or(path)
                                                            .to_path_buf();
                                                        open_folder_path = Some(folder);
                                                    }
                                                }
                                                DownloadState::Running => {}
                                            },
                                        );
                                    });
                                    match &entry.state {
                                        DownloadState::Queued => {
                                            ui.label(text("En attente", "Queued"));
                                        }
                                        DownloadState::Running => {
                                            if let Some((completed, total)) = entry.pages {
                                                let label = if completed == total {
                                                    text("Finalisation…", "Finishing…").to_owned()
                                                } else {
                                                    format!("{completed} / {total} pages")
                                                };
                                                ui.add(
                                                    egui::ProgressBar::new(
                                                        completed as f32 / total.max(1) as f32,
                                                    )
                                                    .text(label),
                                                );
                                            } else {
                                                ui.horizontal(|ui| {
                                                    ui.spinner();
                                                    ui.label(text(
                                                        "Chargement des pages…",
                                                        "Loading pages…",
                                                    ));
                                                });
                                            }
                                        }
                                        DownloadState::Complete(_) => {
                                            ui.label(text("Terminé", "Complete"));
                                        }
                                        DownloadState::Failed(error) => {
                                            ui.colored_label(
                                                ui.visuals().error_fg_color,
                                                localized_format!(
                                                    "Échec : {error}",
                                                    "Failed: {error}"
                                                ),
                                            );
                                        }
                                    }
                                });
                            }
                        });
                    });
                });
            if !cancel_urls.is_empty() {
                let mut cancelled = self.cancelled_downloads.lock().unwrap();
                for url in &cancel_urls {
                    cancelled.insert(url.clone());
                }
                self.queue.retain(|entry| !cancel_urls.contains(&entry.url));
            }
            if retry_failed_all {
                for entry in &self.queue {
                    if matches!(entry.state, DownloadState::Failed(_)) && entry.job.is_some() {
                        retry_urls.push(entry.url.clone());
                    }
                }
            }
            if !retry_urls.is_empty() {
                for url in retry_urls {
                    if let Some(entry) = self.queue.iter_mut().find(|entry| entry.url == url) {
                        if let Some(meta) = entry.job.clone() {
                            let queued = self.download_jobs.send(Job::Download {
                                provider: meta.provider,
                                url: entry.url.clone(),
                                series_url: meta.series_url,
                                series_title: meta.series_title,
                                chapter_title: meta.chapter_title,
                                scanlation_group_id: meta.scanlation_group_id,
                                scanlation_group_name: meta.scanlation_group_name,
                            });
                            entry.pages = None;
                            entry.state = if queued.is_ok() {
                                DownloadState::Queued
                            } else {
                                DownloadState::Failed(
                                    text(
                                        "File de téléchargement indisponible",
                                        "The download queue is unavailable",
                                    )
                                    .into(),
                                )
                            };
                        }
                    }
                }
            }
            if let Some(folder) = open_folder_path {
                open_directory_in_file_manager(&folder);
            }
            if let Some((chapter_id, path)) = open_reader_path {
                self.open_reader(chapter_id, path);
            }
            if clear_queue {
                self.queue.retain(|entry| entry.state.active());
            }
            let clicked_outside = ctx.input(|input| {
                input.pointer.any_pressed()
                    && input.pointer.interact_pos().is_some_and(|pos| {
                        !drawer_area.response.rect.contains(pos) && !header_rect.contains(pos)
                    })
            });
            if close_queue || (pane_progress >= 0.99 && clicked_outside) {
                self.queue_open = false;
            }
        }
        if self.section != 5 {
            egui::TopBottomPanel::bottom("app_status_bar")
                .frame(
                    egui::Frame::default()
                        .fill(ctx.style().visuals.window_fill)
                        .inner_margin(egui::Margin::symmetric(16.0, 6.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        let color = if is_error_status(&self.status) {
                            ui.visuals().error_fg_color
                        } else {
                            crate::theme::weak_text(ui.visuals())
                        };
                        ui.label(RichText::new(&self.status).small().color(color));
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            if self.auto_scan_enabled {
                                let remaining = self
                                    .next_scan
                                    .saturating_duration_since(Instant::now())
                                    .as_secs();
                                let mins = remaining / 60;
                                let secs = remaining % 60;
                                ui.label(
                                    RichText::new(localized_format!(
                                        "Prochaine vérification : {mins:02}:{secs:02}",
                                        "Next check: {mins:02}:{secs:02}"
                                    ))
                                    .small()
                                    .color(crate::theme::weak_text(ui.visuals())),
                                );
                            }
                            if let Some(path) = self.downloads.first() {
                                ui.label(
                                    RichText::new(localized_format!(
                                        "Dernier téléchargement · {path}",
                                        "Last download · {path}"
                                    ))
                                    .small()
                                    .color(crate::theme::success_text()),
                                );
                            }
                        });
                    });
                });
        }
        if self.section == 0 {
            self.dashboard(ctx);
        } else if self.section == 5 {
            self.reader_view(ctx);
        } else if self.section == 6 {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::same(16.0)),
                )
                .show(ctx, |ui| {
                    let panel_width = (ctx.screen_rect().width() - 36.0).max(200.0);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_max_width(panel_width);
                            ui.label(RichText::new(text("Thèmes", "Themes")).size(24.0).strong());
                            ui.label(
                                RichText::new(text("Choisis une palette. Elle s’applique et s’enregistre immédiatement.", "Choose a palette to apply and save it immediately."))
                                    .small()
                                    .color(crate::theme::weak_text(ui.visuals())),
                            );
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui.button(text("Importer un thème…", "Import theme…")).clicked() {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .add_filter(text("Thème JSON", "Theme JSON"), &["json"])
                                        .pick_file()
                                    {
                                        match std::fs::read(&path)
                                            .map_err(|e| localized_format!("Lecture impossible : {e}", "Could not read the file: {e}"))
                                            .and_then(|bytes| crate::theme::parse_theme_json(&bytes))
                                        {
                                            Ok(colors) => {
                                                self.theme_config.custom = colors;
                                                self.theme_config.choice = ThemeChoice::Custom;
                                                self.theme_config.apply(ctx);
                                                self.theme_json_input = self.theme_config.colors().to_tagged_json();
                                                match self.theme_config.save() {
                                                    Ok(()) => {
                                                        self.status = text("Thème personnalisé importé et appliqué", "Custom theme imported and applied").into();
                                                    }
                                                    Err(error) => {
                                                        self.status = localized_format!("Impossible d’enregistrer le thème : {error}", "Could not save the theme: {error}");
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                self.status = localized_format!("Import du thème impossible : {error}", "Could not import the theme: {error}");
                                            }
                                        }
                                    }
                                }
                                if ui.button(text("Exporter le thème…", "Export theme…")).clicked() {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .add_filter(text("Thème JSON", "Theme JSON"), &["json"])
                                        .set_file_name("rustyneko-theme.json")
                                        .save_file()
                                    {
                                        let export = ThemeConfig {
                                            choice: ThemeChoice::Custom,
                                            custom: self.theme_config.colors(),
                                            ..self.theme_config.clone()
                                        };
                                        match export.save_to(&path) {
                                            Ok(()) => {
                                                self.status = localized_format!("Thème exporté vers {}", "Theme exported to {}", path.display());
                                            }
                                            Err(error) => {
                                                self.status = localized_format!("Export du thème impossible : {error}", "Could not export the theme: {error}");
                                            }
                                        }
                                    }
                                }
                            });
                            ui.add_space(12.0);

                            let spacing = 12.0_f32;
                            let available = panel_width;
                            let count = ThemeChoice::ALL.len().max(1);
                            let cols = (((available + spacing) / (165.0 + spacing))
                                .floor()
                                .max(1.0) as usize)
                                .min(count);
                            let card_outer_width =
                                ((available - spacing * (cols.saturating_sub(1) as f32))
                                    / cols as f32)
                                    .floor()
                                    .max(130.0);
                            let card_height = 88.0_f32;
                            let inner_width = (card_outer_width - 20.0).max(110.0);
                            for (row_idx, row_choices) in ThemeChoice::ALL.chunks(cols).enumerate() {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = spacing;
                                    for (col_idx, choice) in row_choices.iter().cloned().enumerate() {
                                        let index = row_idx * cols + col_idx;
                                        let palette = ThemeConfig {
                                            choice: choice.clone(),
                                            custom: self.theme_config.custom.clone(),
                                            ..ThemeConfig::default()
                                        }
                                        .colors();
                                        let active = self.theme_config.choice == choice;
                                        let background = ThemeColors::color(palette.background);
                                        let surface = ThemeColors::color(palette.surface);
                                        let accent = ThemeColors::color(palette.accent);
                                        let border = ThemeColors::color(palette.border);
                                        let cell = ui.allocate_ui_with_layout(
                                            Vec2::new(card_outer_width, card_height),
                                            egui::Layout::top_down(Align::Min),
                                            |ui| {
                                                egui::Frame::group(ui.style())
                                                    .fill(surface)
                                                    .stroke(egui::Stroke::new(
                                                        if active { 2.0_f32 } else { 1.0_f32 },
                                                        if active { accent } else { border },
                                                    ))
                                                    .rounding(10.0)
                                                    .inner_margin(9.0)
                                                    .show(ui, |ui| {
                                                        ui.set_min_size(Vec2::new(
                                                            inner_width,
                                                            card_height - 20.0,
                                                        ));
                                                        ui.set_max_size(Vec2::new(
                                                            inner_width,
                                                            card_height - 20.0,
                                                        ));
                                                        let (preview, _) = ui.allocate_exact_size(
                                                            Vec2::new(inner_width, 38.0),
                                                            egui::Sense::hover(),
                                                        );
                                                        ui.painter().rect_filled(
                                                            preview,
                                                            6.0,
                                                            background,
                                                        );
                                                        ui.painter().rect_filled(
                                                            egui::Rect::from_min_size(
                                                                preview.min + Vec2::new(7.0, 7.0),
                                                                Vec2::new(40.0, 24.0),
                                                            ),
                                                            4.0,
                                                            surface,
                                                        );
                                                        ui.painter().rect_filled(
                                                            egui::Rect::from_min_size(
                                                                preview.min + Vec2::new(52.0, 7.0),
                                                                Vec2::new(24.0, 24.0),
                                                            ),
                                                            4.0,
                                                            accent,
                                                        );
                                                        let bar1_w = (inner_width - 96.0).max(20.0);
                                                        let bar2_w = (inner_width - 106.0).max(16.0);
                                                        ui.painter().rect_filled(
                                                            egui::Rect::from_min_size(
                                                                preview.min + Vec2::new(88.0, 7.0),
                                                                Vec2::new(bar1_w, 4.0),
                                                            ),
                                                            2.0,
                                                            ThemeColors::color(palette.text),
                                                        );
                                                        ui.painter().rect_filled(
                                                            egui::Rect::from_min_size(
                                                                preview.min + Vec2::new(88.0, 16.0),
                                                                Vec2::new(bar2_w, 4.0),
                                                            ),
                                                            2.0,
                                                            ThemeColors::color(palette.muted_text),
                                                        );
                                                        ui.add_space(5.0);
                                                        // Use the preview palette's
                                                        // text color, not the active
                                                        // theme's (which would be
                                                        // invisible on light cards).
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(choice.label())
                                                                    .strong()
                                                                    .color(ThemeColors::color(
                                                                        palette.text,
                                                                    )),
                                                            )
                                                            .truncate(),
                                                        );
                                                    })
                                            },
                                        );
                                        if ui
                                            .interact(
                                                cell.response.rect,
                                                ui.id().with(("theme_card", index)),
                                                egui::Sense::click(),
                                            )
                                            .clicked()
                                        {
                                            self.theme_config.choice = choice;
                                            self.theme_config.apply(ctx);
                                            self.theme_json_input = self.theme_config.colors().to_tagged_json();
                                            if let Err(error) = self.theme_config.save() {
                                                self.status = localized_format!("Impossible d’enregistrer le thème : {error}", "Could not save the theme: {error}"
                                                );
                                            }
                                        }
                                    }
                                });
                                ui.add_space(spacing);
                            }

                            ui.add_space(10.0);
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().window_fill)
                                .rounding(10.0)
                                .inner_margin(12.0)
                                .show(ui, |ui| {
                                    ui.set_min_width((available - 26.0).max(160.0));
                                    ui.label(RichText::new(text("Code thème personnalisé (JSON)", "Custom theme code (JSON)")).strong());
                                    ui.label(
                                        RichText::new(text(
                                            "Une couleur par ligne, avec son rôle : background (fond), surface (cartes/champs), surface_alt (boutons), border, text (texte principal), muted_text (texte secondaire), accent, accent_hover, success.",
                                            "One color per line with its role: background, surface (cards/fields), surface_alt (buttons), border, text (main text), muted_text (secondary text), accent, accent_hover, success.",
                                        ))
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.add_space(6.0);
                                    ui.add(
                                        egui::TextEdit::multiline(&mut self.theme_json_input)
                                            .code_editor()
                                            .desired_rows(11)
                                            .desired_width((available - 30.0).max(160.0)),
                                    );
                                    ui.add_space(6.0);
                                    if ui.button(text("Appliquer le code", "Apply code")).clicked() {
                                        match crate::theme::parse_theme_json(
                                            self.theme_json_input.as_bytes(),
                                        ) {
                                            Ok(colors) => {
                                                self.theme_config.custom = colors;
                                                self.theme_config.choice = ThemeChoice::Custom;
                                                self.theme_config.apply(ctx);
                                                self.theme_json_input = self.theme_config.colors().to_tagged_json();
                                                match self.theme_config.save() {
                                                    Ok(()) => {
                                                        self.status = text("Code thème personnalisé appliqué et enregistré", "Custom theme code applied and saved").into();
                                                    }
                                                    Err(error) => {
                                                        self.status = localized_format!("Impossible d’enregistrer le thème : {error}", "Could not save the theme: {error}");
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                self.status = localized_format!("Import du thème impossible : {error}", "Could not import the theme: {error}");
                                            }
                                        }
                                    }
                                });

                            if self.theme_config.choice == ThemeChoice::Custom {
                                ui.add_space(14.0);
                                egui::Frame::group(ui.style())
                                    .fill(ui.visuals().window_fill)
                                    .rounding(10.0)
                                    .inner_margin(12.0)
                                    .show(ui, |ui| {
                                        ui.label(RichText::new(text("Palette personnalisée", "Custom palette")).strong());
                                        ui.label(
                                            RichText::new(text("Chaque couleur est modifiable ; les changements sont enregistrés automatiquement.", "Edit any color. Changes save automatically."))
                                                .small()
                                                .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                        ui.add_space(8.0);
                                        let original = self.theme_config.custom.clone();
                                        let mut values = [
                                            original.background,
                                            original.surface,
                                            original.surface_alt,
                                            original.border,
                                            original.text,
                                            original.muted_text,
                                            original.accent,
                                            original.accent_hover,
                                            original.success,
                                        ];
                                        let labels = [
                                            text("Fond", "Background"),
                                            "Surface",
                                            text("Surface secondaire", "Secondary surface"),
                                            text("Bordure", "Border"),
                                            text("Texte", "Text"),
                                            text("Texte atténué", "Muted text"),
                                            "Accent",
                                            text("Accent survolé", "Hover accent"),
                                            text("Succès", "Success"),
                                        ];
                                        egui::Grid::new("custom-theme-colors")
                                            .num_columns(3)
                                            .spacing(Vec2::new(12.0, 8.0))
                                            .show(ui, |ui| {
                                                for index in 0..values.len() {
                                                    ui.horizontal(|ui| {
                                                        ui.label(labels[index]);
                                                        let mut color =
                                                            ThemeColors::color(values[index]);
                                                        ui.color_edit_button_srgba(&mut color);
                                                        values[index] = pack_color(color);
                                                    });
                                                    if index % 3 == 2 {
                                                        ui.end_row();
                                                    }
                                                }
                                            });

                                        if ui.button(text("Réinitialiser la palette", "Reset palette")).clicked() {
                                            self.theme_config.custom = ThemeColors::rustyneko();
                                            self.theme_config.apply(ctx);
                                            self.theme_json_input = self.theme_config.colors().to_tagged_json();
                                            self.theme_save_deadline = None;
                                            if let Err(error) = self.theme_config.save() {
                                                self.status = localized_format!("Impossible d’enregistrer le thème : {error}", "Could not save the theme: {error}"
                                                );
                                            }
                                        } else if values
                                            != [
                                                original.background,
                                                original.surface,
                                                original.surface_alt,
                                                original.border,
                                                original.text,
                                                original.muted_text,
                                                original.accent,
                                                original.accent_hover,
                                                original.success,
                                            ]
                                        {
                                            self.theme_config.custom = ThemeColors {
                                                background: values[0],
                                                surface: values[1],
                                                surface_alt: values[2],
                                                border: values[3],
                                                text: values[4],
                                                muted_text: values[5],
                                                accent: values[6],
                                                accent_hover: values[7],
                                                success: values[8],
                                            };
                                            self.theme_config.apply(ctx);
                                            self.theme_json_input = self.theme_config.colors().to_tagged_json();
                                            self.theme_save_deadline =
                                                Some(Instant::now() + Duration::from_millis(350));
                                        }
                                    });
                            }
                        });
                });
        } else if self.section == 4 {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::same(16.0)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            apply_settings_scroll_boost(ui);
                            ui.label(RichText::new(text("Préférences", "Settings")).size(24.0).strong());
                            ui.label(
                                RichText::new(app_version_label())
                                    .small()
                                    .color(crate::theme::weak_text(ui.visuals())),
                            );
                            ui.add_space(14.0);
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().window_fill)
                                .rounding(12.0)
                                .inner_margin(18.0)
                                .show(ui, |ui| {
                                    self.language_setting(ui);
                                    ui.horizontal_wrapped(|ui| {
                                        let current_label = match self.mangadex_language_choice.as_str() {
                                            "fr" => text("Français (fr)", "French (fr)"),
                                            "all" => text("Toutes les langues", "All languages"),
                                            _ => text("Anglais (en)", "English (en)"),
                                        };
                                        egui::ComboBox::from_label(text(
                                            "Langue des chapitres MangaDex",
                                            "MangaDex chapter language",
                                        ))
                                        .selected_text(current_label)
                                        .show_ui(ui, |ui| {
                                            for (code, label) in [
                                                ("en", text("Anglais (en)", "English (en)")),
                                                ("fr", text("Français (fr)", "French (fr)")),
                                                ("all", text("Toutes les langues", "All languages")),
                                            ] {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.mangadex_language_choice,
                                                        code.to_owned(),
                                                        label,
                                                    )
                                                    .changed()
                                                {
                                                    *self.mangadex_language.lock().unwrap() =
                                                        self.mangadex_language_choice.clone();
                                                    let _ = self.persist_preferences();
                                                }
                                            }
                                        });
                                    });
                                    ui.separator();
                                    let directory_sync_result =
                                        self.download_settings_ui(ui).directory_sync;
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(text("Fichier de favoris", "Bookmarks file"));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.text_edit_singleline(&mut self.bookmarks_file);
                                        if ui.button(text("Choisir l’emplacement…", "Choose location…")).clicked() {
                                            let mut dialog = rfd::FileDialog::new()
                                                .set_title(text("Choisir le fichier de favoris RustyNeko", "Choose the RustyNeko bookmarks file"))
                                                .add_filter(text("Favoris JSON", "Bookmarks JSON"), &["json"])
                                                .set_file_name("bookmarks.json");
                                            let current = PathBuf::from(&self.bookmarks_file);
                                            if let Some(parent) = current.parent().filter(|p| p.is_dir()) {
                                                dialog = dialog.set_directory(parent);
                                            }
                                            if let Some(path) = dialog.save_file() {
                                                self.bookmarks_file = path.display().to_string();
                                            }
                                        }
                                    });
                                    ui.label(
                                        RichText::new(text("Au changement d’emplacement, les favoris actuels sont fusionnés avec le fichier choisi.", "Changing the location merges your current bookmarks into the selected file."))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(
                                        RichText::new(text("Favoris HakuNeko", "HakuNeko bookmarks"))
                                            .strong()
                                            .size(17.0),
                                    );
                                    ui.label(text("Chemin vers le fichier JSON hakuneko.bookmarks", "Path to the hakuneko.bookmarks JSON file"));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.text_edit_singleline(&mut self.hakuneko_bookmarks_path);
                                        if ui.button(text("Choisir un fichier…", "Choose file…")).clicked() {
                                            if let Some(path) = rfd::FileDialog::new()
                                                .add_filter(
                                                    text("Favoris HakuNeko", "HakuNeko bookmarks"),
                                                    &["bookmarks", "json"],
                                                )
                                                .pick_file()
                                            {
                                                self.hakuneko_bookmarks_path =
                                                    path.display().to_string();
                                            }
                                        }
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button(text("Importer les favoris compatibles", "Import supported bookmarks")).clicked() {
                                            self.import_hakuneko_bookmarks();
                                        }
                                        if ui
                                            .add_enabled(
                                                !self.bookmarks.is_empty(),
                                                egui::Button::new(text(
                                                    "Exporter en format HakuNeko…",
                                                    "Export HakuNeko bookmarks…",
                                                )),
                                            )
                                            .clicked()
                                        {
                                            if let Some(path) = rfd::FileDialog::new()
                                                .add_filter(
                                                    text("Favoris HakuNeko", "HakuNeko bookmarks"),
                                                    &["bookmarks", "json"],
                                                )
                                                .set_file_name("hakuneko.bookmarks")
                                                .save_file()
                                            {
                                                let export_items: Vec<crate::bookmark_import::ImportedBookmark> = self
                                                    .bookmarks
                                                    .iter()
                                                    .map(|b| crate::bookmark_import::ImportedBookmark {
                                                        title: b.title.clone(),
                                                        provider: b.provider,
                                                        url: b.url.clone(),
                                                    })
                                                    .collect();
                                                match crate::bookmark_import::export_hakuneko_bookmarks(&export_items)
                                                    .and_then(|bytes| std::fs::write(&path, bytes).map_err(anyhow::Error::from))
                                                {
                                                    Ok(()) => {
                                                        self.status = localized_format!(
                                                            "Favoris exportés vers {}",
                                                            "Bookmarks exported to {}",
                                                            path.display()
                                                        );
                                                    }
                                                    Err(error) => {
                                                        self.status = error.to_string();
                                                    }
                                                }
                                            }
                                        }
                                    });
                                    ui.label(
                                        RichText::new(text("Seuls les connecteurs déjà pris en charge sont importés. Les autres favoris sont comptés comme ignorés; le fichier d’origine n’est pas modifié.", "Bookmarks from supported connectors are imported. Other bookmarks are counted as skipped. The source file is preserved."))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(
                                        RichText::new(text("Covers locales", "Local covers"))
                                            .strong()
                                            .size(17.0),
                                    );
                                    let cover_directory = local_cover_directory();
                                    let cover_summary = match self.cached_missing_covers_count(ctx) {
                                        Some(count) => localized_format!(
                                            "{count} manga(s) sans cover locale · dossier : {}",
                                            "{count} series missing a local cover · folder: {}",
                                            cover_directory.display()
                                        ),
                                        None => localized_format!(
                                            "Vérification des covers locales… · dossier : {}",
                                            "Checking local covers… · folder: {}",
                                            cover_directory.display()
                                        ),
                                    };
                                    ui.label(
                                        RichText::new(cover_summary)
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    if ui
                                        .add_enabled(
                                            !self.cover_refresh_in_flight && !self.bookmarks.is_empty(),
                                            egui::Button::new(if self.cover_refresh_in_flight {
                                                text("Recherche des covers…", "Refreshing covers…")
                                            } else {
                                                text(
                                                    "Rechercher les covers manquantes",
                                                    "Fetch missing covers",
                                                )
                                            }),
                                        )
                                        .clicked()
                                    {
                                        self.refresh_missing_covers();
                                    }
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(
                                        RichText::new(text("Règles et paramètres JSON", "Rules and settings JSON"))
                                            .strong()
                                            .size(17.0),
                                    );
                                    ui.label(
                                        RichText::new(text("Importe ou exporte les réglages (délais, CBZ, dossier global et dossiers personnalisés par manga).", "Import or export settings for request delays, CBZ and global or per-manga download folders."))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button(text("Importer règles / paramètres…", "Import rules and settings…")).clicked() {
                                            if let Some(path) = rfd::FileDialog::new()
                                                .add_filter(text("Paramètres JSON", "Settings JSON"), &["json"])
                                                .pick_file()
                                            {
                                                if let Err(error) = self.import_preferences_file(&path) {
                                                    self.status = error;
                                                }
                                            }
                                        }
                                        if ui.button(text("Exporter les paramètres…", "Export settings…")).clicked() {
                                            if let Some(path) = rfd::FileDialog::new()
                                                .add_filter(text("Paramètres JSON", "Settings JSON"), &["json"])
                                                .set_file_name("rustyneko-preferences.json")
                                                .save_file()
                                            {
                                                match self.export_preferences_file(&path) {
                                                    Ok(()) => {
                                                        self.status = localized_format!("Paramètres exportés vers {}", "Settings exported to {}",
                                                            path.display()
                                                        );
                                                    }
                                                    Err(error) => {
                                                        self.status = error;
                                                    }
                                                }
                                            }
                                        }
                                    });
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(
                                        RichText::new(text("Vérification automatique et notifications", "Automatic checks and notifications"))
                                            .strong()
                                            .size(17.0),
                                    );
                                    let mut auto_scan_changed = false;
                                    if ui
                                        .checkbox(
                                            &mut self.auto_scan_enabled,
                                            text("Activer la vérification automatique au démarrage", "Enable automatic checks"),
                                        )
                                        .changed()
                                    {
                                        auto_scan_changed = true;
                                    }
                                    ui.add_enabled_ui(self.auto_scan_enabled, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(text("Intervalle (minutes)", "Interval (minutes)"));
                                            if ui
                                                .add(
                                                    egui::DragValue::new(
                                                        &mut self.auto_scan_interval_minutes,
                                                    )
                                                    .range(1..=1440)
                                                    .suffix(" min"),
                                                )
                                                .changed()
                                            {
                                                auto_scan_changed = true;
                                            }
                                        });
                                    });
                                    if auto_scan_changed {
                                        self.auto_scan_interval_minutes =
                                            self.auto_scan_interval_minutes.clamp(1, 1440);
                                        self.next_scan = Instant::now()
                                            + Duration::from_secs(
                                                self.auto_scan_interval_minutes * 60,
                                            );
                                        if let Err(error) = self.persist_preferences() {
                                            self.status = error;
                                        }
                                    }
                                    let previous_auto_download = self.auto_download;
                                    if ui
                                        .checkbox(
                                            &mut self.auto_download,
                                            text("Télécharger automatiquement les nouveaux chapitres", "Automatically download new chapters"),
                                        )
                                        .changed()
                                    {
                                        if let Err(error) = self.persist_preferences() {
                                            self.auto_download = previous_auto_download;
                                            self.status = error;
                                        } else if self.auto_download {
                                            self.resume_detected_downloads();
                                        }
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.desktop_notifications,
                                            text("Notifier sur le bureau lors de nouveaux chapitres", "Send desktop notifications for new chapters"),
                                        )
                                        .changed()
                                    {
                                        if let Err(error) = self.persist_preferences() {
                                            self.status = error;
                                        }
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.log_enabled,
                                            text(
                                                "Activer les logs dans un fichier (max 512 Ko)",
                                                "Enable file logging (max 512 KB)",
                                            ),
                                        )
                                        .changed()
                                    {
                                        let previous_log_enabled = !self.log_enabled;
                                        if let Err(error) = self.persist_preferences() {
                                            self.log_enabled = previous_log_enabled;
                                            self.status = error;
                                        } else {
                                            crate::logger::set_enabled(self.log_enabled);
                                            if self.log_enabled {
                                                crate::logger::info(format!(
                                                    "File logging enabled (max 512 KiB, path={})",
                                                    crate::logger::log_file_path().display()
                                                ));
                                            }
                                        }
                                    }
                                    if self.log_enabled {
                                        ui.label(
                                            RichText::new(
                                                crate::logger::log_file_path()
                                                    .display()
                                                    .to_string(),
                                            )
                                            .size(12.0)
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                    }
                                    ui.add_space(12.0);
                                    ui.label(RichText::new(text("Apparence", "Appearance")).strong().size(17.0));
                                    ui.horizontal_wrapped(|ui| {
                                        egui::ComboBox::from_label(text("Thème", "Theme"))
                                            .selected_text(self.theme_config.choice.label())
                                            .show_ui(ui, |ui| {
                                                for choice in ThemeChoice::ALL {
                                                    let selected = self.theme_config.choice == choice;
                                                    if ui
                                                        .selectable_label(selected, choice.label())
                                                        .clicked()
                                                    {
                                                        self.theme_config.choice = choice;
                                                        self.theme_config.apply(ctx);
                                                    }
                                                }
                                            });
                                        if ui.button(text("Gérer les thèmes", "Manage themes")).clicked() {
                                            self.section = 6;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label(text("Échelle de l'interface", "UI scale"));
                                        let scale_resp = ui.add(
                                            egui::Slider::new(&mut self.theme_config.ui_scale, 0.8..=1.5)
                                                .step_by(0.05)
                                                .suffix("x"),
                                        );
                                        if scale_resp.changed() {
                                            self.theme_config.apply(ctx);
                                        }
                                        if scale_resp.drag_stopped() || scale_resp.lost_focus() {
                                            let _ = self.theme_config.save();
                                        }
                                    });
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(RichText::new(text("Réseau (redémarrage requis)", "Network (restart required)")).strong().size(17.0));
                                    ui.horizontal(|ui| {
                                        ui.label(text("Proxy HTTP/SOCKS", "HTTP/SOCKS proxy"));
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.http_proxy)
                                                .hint_text("http://127.0.0.1:8080"),
                                        );
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label(text("User-Agent personnalisé", "Custom User-Agent"));
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.custom_user_agent)
                                                .hint_text("Mozilla/5.0 RustyNeko/0.1"),
                                        );
                                    });
                                    if ui.button(text("Enregistrer", "Save")).clicked() {
                                        if let Err(error) = self.theme_config.save() {
                                            self.status = localized_format!("Impossible d’enregistrer le thème : {error}", "Could not save the theme: {error}"
                                            );
                                        } else {
                                            self.theme_save_deadline = None;
                                        }
                                        let directory_result = match directory_sync_result {
                                            Some(result) => result,
                                            None if normalize_directory_input(
                                                &self.download_directory,
                                            )
                                            .as_ref()
                                                != Some(&*self.output_dir.lock().unwrap()) =>
                                            {
                                                let directory =
                                                    PathBuf::from(&self.download_directory);
                                                self.apply_download_directory(directory)
                                            }
                                            None => Ok(false),
                                        };
                                        match directory_result {
                                            Ok(changed_folder) => {
                                                match normalized_bookmarks_path(&self.bookmarks_file) {
                                                    Ok(bookmarks_path) => match save_bookmarks_to_new_path(&self.bookmarks, &bookmarks_path) {
                                                        Ok(bookmarks) => {
                                                            self.bookmarks = bookmarks;
                                                            self.bookmarks_path = bookmarks_path.clone();
                                                            self.bookmarks_file = bookmarks_path.display().to_string();
                                                            match self.persist_preferences() {
                                                                Ok(()) => {
                                                                    *self.delay.lock().unwrap() = self.request_delays;
                                                                    self.cbz.store(self.export_cbz, Ordering::Relaxed);
                                                                    self.status = text("Préférences enregistrées", "Settings saved").into();
                                                                    if changed_folder && self.chapters.is_empty() {
                                                                        if let Some(series) = self.selected.clone() {
                                                                            self.select_series(series);
                                                                        }
                                                                    }
                                                                }
                                                                Err(error) => self.status = error,
                                                            }
                                                        }
                                                        Err(error) => self.status = error,
                                                    },
                                                    Err(error) => self.status = error,
                                                }
                                            }
                                            Err(error) => self.status = error,
                                        }
                                    }
                                });
                            ui.add_space(12.0);
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().window_fill)
                                .rounding(12.0)
                                .inner_margin(18.0)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(text(
                                            "Lisibilité des petits textes",
                                            "Small text readability",
                                        ))
                                        .strong()
                                        .size(17.0),
                                    );
                                    ui.label(
                                        RichText::new(text(
                                            "Ajuste la taille et le contraste des textes secondaires.",
                                            "Adjust the size and contrast of secondary text.",
                                        ))
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.add_space(6.0);
                                    let mut appearance_changed = false;
                                    appearance_changed |= ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.theme_config.small_text_size,
                                                8.0..=16.0,
                                            )
                                            .text(text(
                                                "Taille des petits textes",
                                                "Small text size",
                                            )),
                                        )
                                        .changed();
                                    appearance_changed |= ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.theme_config.small_text_contrast,
                                                0.0..=1.0,
                                            )
                                            .text(text(
                                                "Contraste des petits textes",
                                                "Small text contrast",
                                            )),
                                        )
                                        .changed();
                                    if appearance_changed {
                                        self.theme_config.apply(ctx);
                                        self.theme_save_deadline = Some(
                                            Instant::now() + Duration::from_millis(350),
                                        );
                                    }
                                });
                            ui.add_space(12.0);
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().window_fill)
                                .rounding(12.0)
                                .inner_margin(18.0)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new("AniList").strong().size(17.0));
                                        if self.anilist_pending {
                                            ui.spinner();
                                        }
                                    });
                                    let configured = !self.anilist.client_id.trim().is_empty()
                                        && !self.anilist.client_secret.trim().is_empty();
                                    ui.label(
                                        RichText::new(text(
                                            "Connecte ton compte pour synchroniser ta liste de lecture.",
                                            "Connect your account to sync your reading list.",
                                        ))
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.add_space(8.0);
                                    if self.anilist_pending {
                                        if self.anilist_waiting_for_browser {
                                            ui.label(
                                                RichText::new(text(
                                                    "Autorise RustyNeko dans la page AniList ouverte dans ton navigateur, puis reviens ici.",
                                                    "Authorize RustyNeko on the AniList page opened in your browser, then come back here.",
                                                ))
                                                .small()
                                                .color(crate::theme::weak_text(ui.visuals())),
                                            );
                                            ui.horizontal_wrapped(|ui| {
                                                if ui
                                                    .button(text(
                                                        "Rouvrir la page AniList",
                                                        "Reopen the AniList page",
                                                    ))
                                                    .clicked()
                                                {
                                                    if let Some(url) =
                                                        self.anilist_pending_url.clone()
                                                    {
                                                        let _ = crate::anilist::open_url(&url);
                                                    }
                                                }
                                                if ui
                                                    .button(text("Annuler", "Cancel"))
                                                    .clicked()
                                                {
                                                    self.cancel_anilist();
                                                }
                                            });
                                        } else {
                                            ui.horizontal(|ui| {
                                                ui.spinner();
                                                ui.label(text(
                                                    "Vérification du jeton auprès d’AniList…",
                                                    "Validating the token with AniList…",
                                                ));
                                            });
                                        }
                                    } else if self.anilist.is_connected() {
                                        if let Some(viewer) = &self.anilist_viewer {
                                            ui.label(
                                                RichText::new(localized_format!(
                                                    "Connecté en tant que {} (ID {})",
                                                    "Connected as {} (ID {})",
                                                    viewer.name,
                                                    viewer.id
                                                ))
                                                .color(crate::theme::success_text()),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new(text(
                                                    "Jeton enregistré. Clique « Vérifier » pour confirmer la connexion.",
                                                    "Token saved. Click “Check” to confirm the connection.",
                                                ))
                                                .small()
                                                .color(crate::theme::weak_text(ui.visuals())),
                                            );
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            if ui.button(text("Vérifier", "Check")).clicked() {
                                                self.refresh_anilist(ctx);
                                            }
                                            if ui
                                                .button(text("Déconnecter", "Disconnect"))
                                                .clicked()
                                            {
                                                self.disconnect_anilist();
                                            }
                                        });
                                        egui::CollapsingHeader::new(text(
                                            "Changer de jeton",
                                            "Change token",
                                        ))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut self.anilist_manual,
                                                    )
                                                    .password(!self.anilist_show_token)
                                                    .desired_width(360.0)
                                                    .hint_text("eyJ…"),
                                                );
                                                ui.checkbox(
                                                    &mut self.anilist_show_token,
                                                    text("Afficher", "Show"),
                                                );
                                                if ui
                                                    .add_enabled(
                                                        !self.anilist_manual.trim().is_empty(),
                                                        egui::Button::new(text(
                                                            "Utiliser ce jeton",
                                                            "Use this token",
                                                        )),
                                                    )
                                                    .clicked()
                                                {
                                                    self.submit_anilist_manual(ctx);
                                                }
                                            });
                                        });
                                    } else {
                                        ui.label(
                                            RichText::new(text(
                                                "Jeton d’accès AniList",
                                                "AniList access token",
                                            ))
                                            .strong(),
                                        );
                                        ui.label(
                                            RichText::new(text(
                                                "Colle ton jeton (il commence généralement par « eyJ… »). RustyNeko le vérifie puis l’enregistre localement.",
                                                "Paste your token (usually starts with “eyJ…”). RustyNeko validates it and stores it locally.",
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                        ui.add_space(6.0);
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.anilist_manual,
                                                )
                                                .password(!self.anilist_show_token)
                                                .desired_width(360.0)
                                                .hint_text("eyJ…"),
                                            );
                                            ui.checkbox(
                                                &mut self.anilist_show_token,
                                                text("Afficher", "Show"),
                                            );
                                            if ui
                                                .add_enabled(
                                                    !self.anilist_manual.trim().is_empty(),
                                                    egui::Button::new(
                                                        RichText::new(text(
                                                            "Se connecter avec ce jeton",
                                                            "Sign in with this token",
                                                        ))
                                                        .strong(),
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                self.submit_anilist_manual(ctx);
                                            }
                                        });
                                        ui.add_space(4.0);
                                        if ui
                                            .button(text(
                                                "Obtenir un jeton via AniList",
                                                "Get a token via AniList",
                                            ))
                                            .clicked()
                                        {
                                            self.fetch_anilist_token(ctx);
                                        }
                                        ui.label(
                                            RichText::new(text(
                                                "Ouvre AniList et récupère un jeton automatiquement, sans client secret.",
                                                "Opens AniList and fetches a token automatically, without a client secret.",
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new(localized_format!(
                                                "L’URL « {} » est une cible de redirection : ne l’ouvre pas directement. Si tu l’utilises, colle le code ou le jeton affiché dans le champ ci-dessus.",
                                                "The “{}” URL is a redirect target: do not open it directly. If you use it, paste the displayed code or token in the field above.",
                                                crate::anilist::PIN_REDIRECT_URI
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                    }
                                    if let Some((success, message)) = &self.anilist_message {
                                        let color = if *success {
                                            crate::theme::success_text()
                                        } else {
                                            ui.visuals().error_fg_color
                                        };
                                        ui.label(RichText::new(message).small().color(color));
                                    }
                                    ui.add_space(6.0);
                                    egui::CollapsingHeader::new(text(
                                        "Connexion par navigateur (OAuth)",
                                        "Browser sign-in (OAuth)",
                                    ))
                                    .show(ui, |ui| {
                                        if configured {
                                            ui.label(
                                                RichText::new(text(
                                                    "Ouvre AniList dans ton navigateur pour autoriser RustyNeko.",
                                                    "Open AniList in your browser to authorize RustyNeko.",
                                                ))
                                                .small()
                                                .color(crate::theme::weak_text(ui.visuals())),
                                            );
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(text(
                                                            "Se connecter avec AniList",
                                                            "Sign in with AniList",
                                                        ))
                                                        .strong(),
                                                    )
                                                    .min_size(Vec2::new(220.0, 32.0)),
                                                )
                                                .clicked()
                                            {
                                                self.connect_anilist(ctx);
                                            }
                                        } else {
                                            ui.label(
                                                RichText::new(text(
                                                    "Crée une application AniList gratuite, puis renseigne son identifiant et son secret dans la configuration ci-dessous.",
                                                    "Create a free AniList application, then fill in its ID and secret in the configuration below.",
                                                ))
                                                .small()
                                                .color(crate::theme::weak_text(ui.visuals())),
                                            );
                                            if ui
                                                .button(text(
                                                    "Créer une application AniList",
                                                    "Create an AniList application",
                                                ))
                                                .clicked()
                                            {
                                                let _ = crate::anilist::open_url(
                                                    crate::anilist::DEVELOPER_URL,
                                                );
                                            }
                                        }
                                        ui.label(
                                            RichText::new(localized_format!(
                                                "Le champ jeton accepte aussi un code d’autorisation si tu utilises l’URL « {} ».",
                                                "The token field also accepts an authorization code if you use the “{}” URL.",
                                                crate::anilist::PIN_REDIRECT_URI
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                    });
                                    egui::CollapsingHeader::new(text(
                                        "Configuration de l’application AniList",
                                        "AniList application configuration",
                                    ))
                                    .default_open(!configured)
                                    .show(ui, |ui| {
                                        egui::Grid::new("anilist-credentials")
                                            .num_columns(2)
                                            .spacing(Vec2::new(10.0, 6.0))
                                            .show(ui, |ui| {
                                                ui.label(text("Client ID", "Client ID"));
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut self.anilist.client_id,
                                                    )
                                                    .desired_width(240.0),
                                                );
                                                ui.end_row();
                                                ui.label(text(
                                                    "Client secret",
                                                    "Client secret",
                                                ));
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut self.anilist.client_secret,
                                                    )
                                                    .password(true)
                                                    .desired_width(240.0),
                                                );
                                                ui.end_row();
                                                ui.label(text(
                                                    "URL de redirection",
                                                    "Redirect URL",
                                                ));
                                                ui.add(
                                                    egui::TextEdit::singleline(
                                                        &mut self.anilist.redirect_uri,
                                                    )
                                                    .desired_width(340.0),
                                                );
                                                ui.end_row();
                                            });
                                        ui.horizontal_wrapped(|ui| {
                                            if ui
                                                .button(text(
                                                    "Copier l’URL de redirection",
                                                    "Copy redirect URL",
                                                ))
                                                .clicked()
                                            {
                                                ui.ctx().copy_text(
                                                    self.anilist.redirect_uri.trim().to_owned(),
                                                );
                                            }
                                            if ui
                                                .button(text(
                                                    "Paramètres développeur AniList",
                                                    "AniList developer settings",
                                                ))
                                                .clicked()
                                            {
                                                let _ = crate::anilist::open_url(
                                                    crate::anilist::DEVELOPER_URL,
                                                );
                                            }
                                        });
                                        ui.label(
                                            RichText::new(localized_format!(
                                                "Enregistre exactement « {} » dans ton application AniList.",
                                                "Register exactly “{}” in your AniList application.",
                                                self.anilist.redirect_uri.trim()
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                        ui.label(
                                            RichText::new(text(
                                                "Le client secret et le jeton sont stockés localement dans anilist.json.",
                                                "The client secret and token are stored locally in anilist.json.",
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                    });
                                    ui.add_space(10.0);
                                    ui.separator();
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new(text(
                                            "Métadonnées de la bibliothèque",
                                            "Library metadata",
                                        ))
                                        .strong()
                                        .size(15.0),
                                    );
                                    ui.label(
                                        RichText::new(text(
                                            "Interroge AniList pour chaque manga téléchargé et écrit un ComicInfo.xml dans son dossier.",
                                            "Queries AniList for every downloaded manga and writes a ComicInfo.xml into its folder.",
                                        ))
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                    ui.horizontal(|ui| {
                                        let idle = !self.metadata_pending && !self.embed_pending;
                                        let generate = egui::Button::new(
                                            RichText::new(text(
                                                "Générer les ComicInfo.xml",
                                                "Generate ComicInfo.xml",
                                            ))
                                            .strong(),
                                        )
                                        .min_size(Vec2::new(220.0, 32.0));
                                        if ui.add_enabled(idle, generate).clicked() {
                                            self.write_library_metadata();
                                        }
                                        let embed = egui::Button::new(
                                            RichText::new(text(
                                                "Intégrer dans les CBZ",
                                                "Embed into CBZs",
                                            ))
                                            .strong(),
                                        )
                                        .min_size(Vec2::new(220.0, 32.0));
                                        if ui.add_enabled(idle, embed).clicked() {
                                            self.embed_library_metadata();
                                        }
                                        if !idle {
                                            ui.spinner();
                                        }
                                    });
                                    ui.label(
                                        RichText::new(text(
                                            "Kavita lit ComicInfo.xml dans les archives : l’intégration réécrit chaque CBZ pour y insérer les métadonnées.",
                                            "Kavita reads ComicInfo.xml inside archives: embedding rewrites each CBZ to insert the metadata.",
                                        ))
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                });
                        });
                });
        } else {
            egui::SidePanel::left("manga_list")
                .default_width(350.0)
                .min_width(275.0)
                .max_width(460.0)
                .resizable(true)
                .frame(
                    egui::Frame::side_top_panel(&ctx.style())
                        .fill(ctx.style().visuals.window_fill)
                        .inner_margin(13.0),
                )
                .show(ctx, |ui| {
                    self.search_controls(ui);
                    ui.label(
                        RichText::new(if self.section == 3 {
                            text("Résultats de recherche", "Search results")
                        } else {
                            text("Bibliothèque", "Library")
                        })
                        .small()
                        .color(crate::theme::weak_text(ui.visuals())),
                    );
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let items: Vec<Series> = if self.section == 3 {
                                self.results.clone()
                            } else {
                                let needle = self.bookmark_filter.trim().to_lowercase();
                                let mut items = self
                                    .bookmarks
                                    .iter()
                                    .filter(|series| {
                                        self.bookmark_source_filter
                                            .is_none_or(|p| series.provider == p)
                                            && (needle.is_empty()
                                                || series.title.to_lowercase().contains(&needle))
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                sort_bookmarks(&mut items);
                                items
                            };
                            if items.is_empty() {
                                ui.add_space(22.0);
                                if self.section == 3 {
                                    if self.pending_search.is_some() {
                                        ui.label(
                                            RichText::new(text(
                                                "Recherche en cours…",
                                                "Searching…",
                                            ))
                                            .strong(),
                                        );
                                        ui.label(
                                            RichText::new(localized_format!(
                                                "Le connecteur {} traite ta demande.",
                                                "{} is processing your search.",
                                                self.search_provider.label()
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                    } else if let Some(error) = &self.search_error {
                                        ui.label(
                                            RichText::new(text(
                                                "La recherche a échoué",
                                                "Search failed",
                                            ))
                                            .strong(),
                                        );
                                        ui.label(
                                            RichText::new(error)
                                                .small()
                                                .color(ui.visuals().error_fg_color),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new(text("Aucun résultat", "No results"))
                                                .strong(),
                                        );
                                        ui.label(
                                            RichText::new(text(
                                                "Lance une recherche ou essaie un autre titre.",
                                                "Run a search or try another title.",
                                            ))
                                            .small()
                                            .color(crate::theme::weak_text(ui.visuals())),
                                        );
                                    }
                                } else {
                                    ui.label(
                                        RichText::new(text(
                                            "Pas encore de favoris",
                                            "No favorites yet",
                                        ))
                                        .strong(),
                                    );
                                    ui.label(
                                        RichText::new(text(
                                            "Recherche un titre pour commencer.",
                                            "Search for a title to get started.",
                                        ))
                                        .small()
                                        .color(crate::theme::weak_text(ui.visuals())),
                                    );
                                }
                            }
                            for item in items {
                                let active = self
                                    .selected
                                    .as_ref()
                                    .map(|m| m.url == item.url)
                                    .unwrap_or(false);
                                let has_custom_folder = self
                                    .series_directories
                                    .lock()
                                    .unwrap()
                                    .contains_key(&item.url);
                                let action = manga_row(
                                    ui,
                                    &item,
                                    active,
                                    self.section != 3,
                                    has_custom_folder,
                                );
                                if action.open {
                                    self.select_series(item.clone());
                                }
                                if action.remove {
                                    let removed = item.clone();
                                    self.bookmarks.retain(|entry| entry.url != item.url);
                                    if let Err(error) =
                                        save_bookmarks(&self.bookmarks_path, &self.bookmarks)
                                    {
                                        self.bookmarks.push(removed);
                                        sort_bookmarks(&mut self.bookmarks);
                                        self.status = error;
                                    } else {
                                        self.forget_series_notifications(&item.url);
                                    }
                                }
                                if action.change_folder {
                                    let initial_dir = self.effective_output_directory(&item.url);
                                    if let Some(picked) = rfd::FileDialog::new()
                                        .set_directory(&initial_dir)
                                        .pick_folder()
                                    {
                                        if let Err(error) = self.set_series_directory(&item, picked)
                                        {
                                            self.status = error;
                                        }
                                    }
                                }
                                if action.reset_folder {
                                    if let Err(error) = self.reset_series_directory(&item) {
                                        self.status = error;
                                    }
                                }
                                if self.section == 3 {
                                    ui.horizontal(|ui| {
                                        let is_saved = self
                                            .bookmarks
                                            .iter()
                                            .any(|entry| entry.url == item.url);
                                        let label = if is_saved {
                                            text("Déjà dans les favoris", "Already in favorites")
                                        } else {
                                            text("Ajouter aux favoris", "Add to favorites")
                                        };
                                        if ui.button(label).clicked() && !is_saved {
                                            self.bookmark(&item);
                                        }
                                    });
                                }
                            }
                        });
                });
            let mut pending_read: Option<(String, PathBuf)> = None;
            egui::CentralPanel::default()
                .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(14.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(text("Liste des chapitres", "Chapters"))
                                    .size(20.0)
                                    .strong(),
                            );
                            ui.label(
                                RichText::new(
                                    self.selected.as_ref().map(|m| m.title.as_str()).unwrap_or(
                                        text(
                                            "Sélectionne un manga à gauche",
                                            "Select a manga from the left panel",
                                        ),
                                    ),
                                )
                                .small()
                                .color(crate::theme::weak_text(ui.visuals())),
                            );
                        });
                        let selected_for_actions = self.selected.clone();
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            if let Some(item) = selected_for_actions.as_ref() {
                                let saved =
                                    self.bookmarks.iter().any(|entry| entry.url == item.url);
                                if saved {
                                    ui.label(
                                        RichText::new(text("Dans les favoris", "In favorites"))
                                            .small()
                                            .color(crate::theme::success_text()),
                                    );
                                } else if ui
                                    .button(text("Ajouter aux favoris", "Add to favorites"))
                                    .clicked()
                                {
                                    self.bookmark(item);
                                }
                                if ui
                                    .add_enabled(
                                        !self.busy,
                                        egui::Button::new(text("Actualiser", "Refresh")),
                                    )
                                    .clicked()
                                {
                                    self.request_chapters(item);
                                }
                            }
                        });
                    });
                    ui.add_space(7.0);
                    let downloaded = self
                        .chapters
                        .iter()
                        .filter(|chapter| chapter.downloaded)
                        .count();
                    let missing = self.chapters.len().saturating_sub(downloaded);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(localized_format!(
                                "{} chapitres",
                                "{} chapters",
                                self.chapters.len()
                            ))
                            .small()
                            .color(crate::theme::weak_text(ui.visuals())),
                        );
                        ui.label(
                            RichText::new(localized_format!(
                                "{downloaded} téléchargés",
                                "{downloaded} downloaded"
                            ))
                            .small()
                            .color(crate::theme::success_text()),
                        );
                        ui.label(
                            RichText::new(localized_format!(
                                "{missing} manquants",
                                "{missing} missing"
                            ))
                            .small()
                            .color(Color32::from_rgb(241, 190, 104)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            if self.selected.is_some() {
                                let dl_response = download_missing_button(ui, missing);
                                if dl_response.clicked() {
                                    self.queue_missing_chapters();
                                }
                                let order = self.chapter_order;
                                let next = order.next();
                                let label = localized_format!(
                                    "Tri des chapitres : {}. Cliquer pour passer à {}.",
                                    "Chapter sort: {}. Click to switch to {}.",
                                    order.label(),
                                    next.label(),
                                );
                                let response = order.button(ui).on_hover_text(&label);
                                response.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        true,
                                        &label,
                                    )
                                });
                                if response.clicked() {
                                    self.chapter_order = next;
                                    self.reset_chapter_scroll = true;
                                }
                            }
                            ui.checkbox(
                                &mut self.only_unread,
                                text("Non-lus uniquement", "Unread only"),
                            );
                            ui.checkbox(
                                &mut self.only_missing,
                                text("Manquants uniquement", "Missing only"),
                            );
                        });
                    });
                    if self.selected.is_some() {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            let filter_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.chapter_filter)
                                    .desired_width(220.0)
                                    .hint_text(text(
                                        "Filtrer (ex: 10-25, *bonus*, team)",
                                        "Filter (e.g. 10-25, *bonus*, group)",
                                    )),
                            );
                            if filter_resp.changed() {
                                self.reset_chapter_scroll = true;
                            }
                            if !self.chapter_filter.is_empty() && ui.small_button("X").clicked() {
                                self.chapter_filter.clear();
                                self.reset_chapter_scroll = true;
                            }
                            if !self.selected_chapters.is_empty() {
                                ui.separator();
                                let sel_count = self.selected_chapters.len();
                                if ui
                                    .small_button(localized_format!(
                                        "Télécharger ({sel_count})",
                                        "Download ({sel_count})"
                                    ))
                                    .clicked()
                                {
                                    if let Some(series) = self.selected.clone() {
                                        let to_queue: Vec<_> = self
                                            .chapters
                                            .iter()
                                            .filter(|c| {
                                                !c.downloaded
                                                    && self.selected_chapters.contains(&c.url)
                                            })
                                            .cloned()
                                            .collect();
                                        let queued = Self::queue_new_chapters(
                                            &self.download_jobs,
                                            &mut self.queue,
                                            &series,
                                            to_queue.iter(),
                                        );
                                        self.show_queued_status(queued);
                                        self.selected_chapters.clear();
                                    }
                                }
                                if ui.small_button(text("Marquer lu", "Mark read")).clicked() {
                                    for c in &self.chapters {
                                        if self.selected_chapters.contains(&c.url) {
                                            self.reader_progress
                                                .set_read(chapter_read_key(c), true);
                                        }
                                    }
                                    let _ = self.reader_progress.save(&self.progress_path);
                                    self.selected_chapters.clear();
                                }
                                if ui
                                    .small_button(text("Marquer non-lu", "Mark unread"))
                                    .clicked()
                                {
                                    for c in &self.chapters {
                                        if self.selected_chapters.contains(&c.url) {
                                            self.reader_progress
                                                .set_read(chapter_read_key(c), false);
                                        }
                                    }
                                    let _ = self.reader_progress.save(&self.progress_path);
                                    self.selected_chapters.clear();
                                }
                                if ui.small_button(text("Désélectionner", "Clear")).clicked() {
                                    self.selected_chapters.clear();
                                    self.last_selected_chapter = None;
                                }
                            }
                        });
                    }
                    ui.separator();
                    if self.selected.is_none() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(80.0);
                            ui.label(
                                RichText::new(text(
                                    "Ta bibliothèque, au même endroit",
                                    "Your library in one place",
                                ))
                                .size(22.0)
                                .strong(),
                            );
                            ui.label(
                                RichText::new(text(
                                    "Choisis un manga à gauche pour parcourir ses chapitres.",
                                    "Select a manga from the left panel to browse its chapters.",
                                ))
                                .color(crate::theme::weak_text(ui.visuals())),
                            );
                        });
                    } else if self.chapters.is_empty() && self.busy {
                        ui.spinner();
                        ui.label(text("Chargement des chapitres…", "Loading chapters…"));
                    } else {
                        let title = self
                            .selected
                            .as_ref()
                            .map(|m| m.title.clone())
                            .unwrap_or_default();
                        let series_url = self
                            .selected
                            .as_ref()
                            .map(|m| m.url.clone())
                            .unwrap_or_default();
                        let shift_held = ctx.input(|input| input.modifiers.shift);
                        let output_root = {
                            let base = self.output_dir.lock().unwrap().clone();
                            let series_dirs = self.series_directories.lock().unwrap();
                            resolve_series_output_directory(
                                &base,
                                &series_dirs,
                                Some(series_url.as_str()),
                            )
                        };
                        let series_id = self
                            .selected
                            .as_ref()
                            .map(|series| {
                                Url::parse(&series.url)
                                    .ok()
                                    .and_then(|url| series.provider.series_id_from_url(&url))
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default();
                        chapter_list(
                            ui,
                            &self.chapters,
                            ChapterListContext {
                                jobs: &self.download_jobs,
                                queue: &mut self.queue,
                                series_url: &series_url,
                                series_title: &title,
                                only_missing: &mut self.only_missing,
                                only_unread: self.only_unread,
                                filter: &self.chapter_filter,
                                selected_chapters: &mut self.selected_chapters,
                                last_selected: &mut self.last_selected_chapter,
                                shift_held,
                                progress: &mut self.reader_progress,
                                progress_path: &self.progress_path,
                                reset_scroll: &mut self.reset_chapter_scroll,
                                order: self.chapter_order,
                                read_request: &mut pending_read,
                                output_root: &output_root,
                                series_id: &series_id,
                            },
                        );
                    }
                });
            if let Some((chapter_id, path)) = pending_read {
                self.open_reader(chapter_id, path);
            }
        }
        if previous_section == 4 && self.section != 4 {
            self.sync_pending_settings();
        }
        let download_active = self.queue.iter().any(|entry| entry.state.active());
        let now = Instant::now();
        let needs_poll = !self.has_event_wakeup
            && background_poll_needed(
                self.busy,
                self.pending_search.is_some() || self.discoveries.iter().any(|row| row.pending),
                !self.chapter_requests_in_flight.is_empty(),
                self.scan_pending,
                download_active,
            );
        let delay = if self.auto_scan_enabled {
            next_ui_repaint_delay(now, self.next_scan, needs_poll).min(Duration::from_secs(1))
        } else if needs_poll {
            Duration::from_millis(120)
        } else {
            Duration::from_secs(3600)
        };
        ctx.request_repaint_after(delay);
    }
}

#[derive(Default)]
struct MangaRowAction {
    open: bool,
    remove: bool,
    change_folder: bool,
    reset_folder: bool,
}

fn manga_row(
    ui: &mut egui::Ui,
    item: &Series,
    selected: bool,
    is_bookmark: bool,
    has_custom_folder: bool,
) -> MangaRowAction {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), egui::Sense::click());
    let visuals = ui.visuals();
    let fill = if selected || response.hovered() {
        visuals.widgets.inactive.bg_fill
    } else {
        visuals.panel_fill
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    if selected {
        ui.painter().rect_filled(
            egui::Rect::from_min_size(rect.min, Vec2::new(3.0, rect.height())),
            2.0,
            visuals.selection.bg_fill,
        );
    }
    let title_rect = rect.shrink2(Vec2::new(12.0, 0.0));
    let (text_rect, icon_rect) = if is_bookmark && title_rect.width() > 36.0 {
        let icon = egui::Rect::from_min_size(
            egui::pos2(title_rect.max.x - 16.0, title_rect.center().y - 8.0),
            Vec2::splat(16.0),
        );
        let text = egui::Rect::from_min_max(
            title_rect.min,
            egui::pos2((icon.min.x - 8.0).max(title_rect.min.x), title_rect.max.y),
        );
        (text, Some(icon))
    } else {
        (title_rect, None)
    };
    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(text_rect), |ui| {
        ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
            ui.add(
                egui::Label::new(RichText::new(&item.title).strong())
                    .truncate()
                    .selectable(false),
            );
        });
    });
    if let Some(icon_rect) = icon_rect {
        ui.put(
            icon_rect,
            egui::Image::new(item.provider.favicon_url())
                .fit_to_exact_size(Vec2::splat(16.0))
                .rounding(3.0)
                .sense(egui::Sense::hover()),
        )
        .on_hover_text(item.provider.label());
    }
    let mut action = MangaRowAction::default();
    response.context_menu(|ui| {
        ui.label(&item.title);
        ui.label(item.provider.label());
        ui.separator();
        if ui.button(text("Copier le nom", "Copy title")).clicked() {
            ui.ctx().copy_text(item.title.clone());
            ui.close_menu();
        }
        if ui
            .button(text(
                "Changer le dossier de ce manga…",
                "Change folder for this manga…",
            ))
            .clicked()
        {
            action.change_folder = true;
            ui.close_menu();
        }
        if has_custom_folder
            && ui
                .button(text("Réinitialiser le dossier", "Reset folder"))
                .clicked()
        {
            action.reset_folder = true;
            ui.close_menu();
        }
        if is_bookmark
            && ui
                .button(text("Retirer des favoris", "Remove from favorites"))
                .clicked()
        {
            action.remove = true;
            ui.close_menu();
        }
    });
    action.open = response.on_hover_text(&item.title).clicked();
    action
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ChapterOrder {
    #[default]
    Connector,
    ReverseConnector,
    Alphabetical,
    ReverseAlphabetical,
}

impl ChapterOrder {
    fn next(self) -> Self {
        match self {
            Self::Connector => Self::ReverseConnector,
            Self::ReverseConnector => Self::Alphabetical,
            Self::Alphabetical => Self::ReverseAlphabetical,
            Self::ReverseAlphabetical => Self::Connector,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Connector => text("ordre du connecteur", "connector order"),
            Self::ReverseConnector => {
                text("ordre du connecteur inversé", "reverse connector order")
            }
            Self::Alphabetical => "A–Z",
            Self::ReverseAlphabetical => "Z–A",
        }
    }

    fn button(self, ui: &mut egui::Ui) -> egui::Response {
        let response = ui.add_sized([32.0, 24.0], egui::Button::new(""));
        let center = response.rect.center() + Vec2::new(-5.0, 0.0);
        let color = ui.style().interact(&response).fg_stroke.color;
        let stroke = Stroke::new(1.5_f32, color);
        let down = matches!(self, Self::Connector | Self::Alphabetical);
        let direction = if down { 1.0 } else { -1.0 };
        let tip = center + Vec2::new(0.0, direction * 5.0);
        let base = center - Vec2::new(0.0, direction * 5.0);
        let wings = center + Vec2::new(0.0, direction * 1.5);
        let painter = ui.painter();
        painter.line_segment([base, tip], stroke);
        painter.line_segment([wings + Vec2::new(-3.0, 0.0), tip], stroke);
        painter.line_segment([wings + Vec2::new(3.0, 0.0), tip], stroke);
        match self {
            Self::Connector | Self::ReverseConnector => {
                for (offset, width) in [(-4.0, 7.0), (0.0, 5.0), (4.0, 3.0)] {
                    let start = center + Vec2::new(6.0, offset);
                    painter.line_segment([start, start + Vec2::new(width, 0.0)], stroke);
                }
            }
            Self::Alphabetical | Self::ReverseAlphabetical => {
                painter.text(
                    center + Vec2::new(9.0, 0.0),
                    egui::Align2::CENTER_CENTER,
                    if down { "A" } else { "Z" },
                    egui::FontId::proportional(11.0),
                    color,
                );
            }
        }
        response
    }

    fn apply(self, chapters: &mut [&Chapter]) {
        match self {
            Self::Connector => {}
            Self::ReverseConnector => chapters.reverse(),
            Self::Alphabetical => chapters.sort_by(|a, b| natural_cmp(&a.title, &b.title)),
            Self::ReverseAlphabetical => chapters.sort_by(|a, b| natural_cmp(&b.title, &a.title)),
        }
    }
}

struct ChapterListContext<'a> {
    jobs: &'a Sender<Job>,
    queue: &'a mut Vec<DownloadEntry>,
    series_url: &'a str,
    series_title: &'a str,
    only_missing: &'a mut bool,
    only_unread: bool,
    filter: &'a str,
    selected_chapters: &'a mut HashSet<String>,
    last_selected: &'a mut Option<String>,
    shift_held: bool,
    progress: &'a mut ProgressStore,
    progress_path: &'a Path,
    reset_scroll: &'a mut bool,
    order: ChapterOrder,
    read_request: &'a mut Option<(String, PathBuf)>,
    output_root: &'a Path,
    series_id: &'a str,
}

fn download_missing_button(ui: &mut egui::Ui, missing: usize) -> egui::Response {
    let enabled = missing > 0;
    let tooltip = if enabled {
        localized_format!(
            "Télécharger tous les chapitres non téléchargés ({missing})",
            "Download all undownloaded chapters ({missing})"
        )
    } else {
        text(
            "Tous les chapitres sont déjà téléchargés",
            "All chapters are already downloaded",
        )
        .to_string()
    };
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            ui.add_sized([28.0, 24.0], egui::Button::new(""))
        })
        .inner
        .on_hover_text(&tooltip)
        .on_disabled_hover_text(&tooltip);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, &tooltip));
    let center = response.rect.center();
    let color = ui.style().interact(&response).fg_stroke.color;
    let stroke = Stroke::new(1.5_f32, color);
    let painter = ui.painter();
    let top = center + Vec2::new(0.0, -5.5);
    let tip = center + Vec2::new(0.0, 2.0);
    painter.line_segment([top, tip], stroke);
    painter.line_segment([center + Vec2::new(-3.5, -1.5), tip], stroke);
    painter.line_segment([center + Vec2::new(3.5, -1.5), tip], stroke);
    let tray_left_top = center + Vec2::new(-5.5, 2.5);
    let tray_left_bottom = center + Vec2::new(-5.5, 5.5);
    let tray_right_bottom = center + Vec2::new(5.5, 5.5);
    let tray_right_top = center + Vec2::new(5.5, 2.5);
    painter.line_segment([tray_left_top, tray_left_bottom], stroke);
    painter.line_segment([tray_left_bottom, tray_right_bottom], stroke);
    painter.line_segment([tray_right_bottom, tray_right_top], stroke);
    response
}

fn open_directory_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

fn spawn_post_download_command(command: &str, file_path: &str) {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return;
    }
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", trimmed]);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", trimmed]);
        c
    };
    cmd.env("RUSTYNEKO_FILE", file_path);
    let _ = cmd.spawn();
}

fn extract_first_number(text: &str) -> Option<f64> {
    let mut started = false;
    let mut dot_seen = false;
    let mut buf = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            started = true;
            buf.push(ch);
        } else if started && ch == '.' && !dot_seen {
            dot_seen = true;
            buf.push(ch);
        } else if started {
            break;
        }
    }
    buf.parse::<f64>().ok()
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            if p[i - 1] == '*' {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if p[i - 1] == '?' || p[i - 1] == t[j - 1] {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[p.len()][t.len()]
}

fn chapter_matches_filter(chapter: &Chapter, raw_filter: &str) -> bool {
    let filter = raw_filter.trim();
    if filter.is_empty() {
        return true;
    }
    if let Some((left, right)) = filter.split_once("..").or_else(|| filter.split_once('-')) {
        if let (Ok(min), Ok(max)) = (left.trim().parse::<f64>(), right.trim().parse::<f64>()) {
            if min <= max {
                if let Some(num) = extract_first_number(&chapter.title) {
                    return num >= min && num <= max;
                }
            }
        }
    }
    let lowered = filter.to_ascii_lowercase();
    let title_lower = chapter.title.to_ascii_lowercase();
    let group_lower = chapter
        .scanlation_group_name
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if lowered.contains('*') || lowered.contains('?') {
        wildcard_match(&lowered, &title_lower) || wildcard_match(&lowered, &group_lower)
    } else {
        title_lower.contains(&lowered) || group_lower.contains(&lowered)
    }
}

fn chapter_list(ui: &mut egui::Ui, chapters: &[Chapter], ctx: ChapterListContext<'_>) {
    let ChapterListContext {
        jobs,
        queue,
        series_url,
        series_title,
        only_missing,
        only_unread,
        filter,
        selected_chapters,
        last_selected,
        shift_held,
        progress,
        progress_path,
        reset_scroll,
        order,
        read_request,
        output_root,
        series_id,
    } = ctx;
    let mut visible: Vec<_> = chapters
        .iter()
        .filter(|c| !*only_missing || !c.downloaded)
        .filter(|c| !only_unread || !progress.is_read(&chapter_read_key(c)))
        .filter(|c| chapter_matches_filter(c, filter))
        .collect();
    if visible.is_empty() {
        *reset_scroll = false;
        ui.centered_and_justified(|ui| {
            ui.label(if *only_missing {
                text("Aucun chapitre manquant", "No missing chapters")
            } else {
                text("Aucun chapitre disponible", "No chapters available")
            });
        });
        return;
    }
    order.apply(&mut visible);
    let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]);
    if *reset_scroll {
        scroll = scroll.vertical_scroll_offset(0.0);
        *reset_scroll = false;
    }
    scroll.show_rows(ui, 34.0, visible.len(), |ui, rows| {
        for row in rows {
            let c = visible[row];
            let read_key = chapter_read_key(c);
            let is_read = progress.is_read(&read_key);
            ui.horizontal(|ui| {
                ui.set_min_height(30.0);
                let mut checked = selected_chapters.contains(&c.url);
                if ui.checkbox(&mut checked, "").changed() {
                    if checked && shift_held {
                        if let Some(prev_url) = last_selected.as_deref() {
                            if let Some(prev_idx) = visible.iter().position(|ch| ch.url == prev_url)
                            {
                                let (lo, hi) = if prev_idx <= row {
                                    (prev_idx, row)
                                } else {
                                    (row, prev_idx)
                                };
                                for item in &visible[lo..=hi] {
                                    selected_chapters.insert(item.url.clone());
                                }
                            }
                        }
                    }
                    if checked {
                        selected_chapters.insert(c.url.clone());
                    } else {
                        selected_chapters.remove(&c.url);
                    }
                    *last_selected = Some(c.url.clone());
                }
                let read_icon = if is_read { "✓" } else { "○" };
                let read_resp = ui.small_button(read_icon).on_hover_text(if is_read {
                    text("Marquer comme non-lu", "Mark as unread")
                } else {
                    text("Marquer comme lu", "Mark as read")
                });
                if read_resp.clicked() {
                    progress.set_read(read_key, !is_read);
                    let _ = progress.save(progress_path);
                }
                let date_width = if c.publication_date.is_some() {
                    72.0 + ui.spacing().item_spacing.x
                } else {
                    0.0
                };
                let downloaded_extra = if c.downloaded {
                    96.0 + ui.spacing().item_spacing.x
                } else {
                    0.0
                };
                let title_width = (ui.available_width()
                    - CHAPTER_ACTION_BUTTON_SIZE[0]
                    - ui.spacing().item_spacing.x
                    - date_width
                    - downloaded_extra)
                    .max(40.0);
                let mut title_text = RichText::new(&c.title);
                if is_read {
                    title_text = title_text.color(crate::theme::weak_text(ui.visuals()));
                } else {
                    title_text = title_text.strong();
                }
                let title_response = ui
                    .add_sized([title_width, 30.0], egui::Label::new(title_text).truncate())
                    .on_hover_text(if c.downloaded {
                        text("Double-cliquez pour lire", "Double-click to read")
                    } else {
                        c.title.as_str()
                    });
                if c.downloaded && title_response.double_clicked() {
                    if let Some(request) =
                        local_read_request(c, output_root, series_id, series_title)
                    {
                        *read_request = Some(request);
                    }
                }
                if let Some(date) = c.publication_date {
                    let label = date.format(text("%d/%m/%Y", "%Y-%m-%d")).to_string();
                    let description = if c.provider == Provider::MangaDot {
                        text("Date d’ajout sur MangaDot", "Date added on MangaDot")
                    } else {
                        text("Date de publication", "Publication date")
                    };
                    ui.add_sized(
                        [72.0, 30.0],
                        egui::Label::new(
                            RichText::new(label)
                                .small()
                                .color(crate::theme::weak_text(ui.visuals())),
                        ),
                    )
                    .on_hover_text(description);
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if c.downloaded {
                        if ui
                            .add_sized(
                                CHAPTER_ACTION_BUTTON_SIZE,
                                egui::Button::new(text("Lire", "Read")),
                            )
                            .clicked()
                        {
                            if let Some(request) =
                                local_read_request(c, output_root, series_id, series_title)
                            {
                                *read_request = Some(request);
                            }
                        }
                        ui.label(
                            RichText::new(text("Téléchargé", "Downloaded"))
                                .small()
                                .color(crate::theme::success_text()),
                        );
                    } else if let Some(entry) = queue
                        .iter()
                        .find(|entry| entry.url == c.url && entry.state.active())
                    {
                        ui.label(match entry.state {
                            DownloadState::Running => text("En cours", "In progress"),
                            _ => text("En attente", "Queued"),
                        });
                    } else if ui
                        .add_sized(
                            CHAPTER_ACTION_BUTTON_SIZE,
                            egui::Button::new(text("Télécharger", "Download")),
                        )
                        .clicked()
                    {
                        let queued = jobs.send(Job::Download {
                            provider: c.provider,
                            url: c.url.clone(),
                            series_url: series_url.to_owned(),
                            series_title: series_title.to_owned(),
                            chapter_title: c.title.clone(),
                            scanlation_group_id: c.scanlation_group_id.clone(),
                            scanlation_group_name: c.scanlation_group_name.clone(),
                        });
                        queue.retain(|entry| entry.url != c.url);
                        queue.push(DownloadEntry {
                            url: c.url.clone(),
                            title: format!("{series_title} · {}", c.title),
                            pages: None,
                            job: Some(DownloadJobMeta {
                                provider: c.provider,
                                series_url: series_url.to_owned(),
                                series_title: series_title.to_owned(),
                                chapter_title: c.title.clone(),
                                scanlation_group_id: c.scanlation_group_id.clone(),
                                scanlation_group_name: c.scanlation_group_name.clone(),
                            }),
                            state: if queued.is_ok() {
                                DownloadState::Queued
                            } else {
                                DownloadState::Failed(
                                    text(
                                        "File de téléchargement indisponible",
                                        "The download queue is unavailable",
                                    )
                                    .into(),
                                )
                            },
                        });
                    }
                });
            });
        }
    });
}
fn default_download_directory() -> PathBuf {
    if let Ok(executable) = std::env::current_exe() {
        if let Some(workspace) = executable.ancestors().skip(1).find(|path| {
            path.join("Cargo.toml").is_file() && path.join("native/Cargo.toml").is_file()
        }) {
            return workspace.join("mangas");
        }
    }
    dirs_next::download_dir()
        .or_else(dirs_next::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("RustyNeko")
        .join("mangas")
}

/// Root folder for mutable app data. Unit tests must never touch the real
/// per-user folder: `App::new()` persists bookmarks and notification state as
/// it is constructed, so a test that runs without redirecting every path could
/// wipe a user's favorites.
fn app_data_root() -> PathBuf {
    crate::storage::data_root()
}

fn data_path() -> PathBuf {
    app_data_root().join("bookmarks.json")
}

fn staging_tempdir(
    export_cbz: bool,
    output_directory: &Path,
) -> Result<Option<tempfile::TempDir>, String> {
    if !export_cbz {
        return Ok(None);
    }
    let staging_root = output_directory.join(".staging");
    std::fs::create_dir_all(&staging_root).map_err(|error| error.to_string())?;
    tempfile::Builder::new()
        .prefix(".rustyneko-")
        .tempdir_in(&staging_root)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn begin_chapter_download(directory: &Path) -> Result<(), String> {
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let marker = directory.join(".in-progress");
    std::fs::write(&marker, b"downloading").map_err(|error| error.to_string())?;
    let complete = directory.join(".complete");
    if complete.exists() {
        std::fs::remove_file(complete).map_err(|error| error.to_string())?;
    }
    let archive = crate::archive::chapter_archive_path(directory);
    if archive.exists() {
        std::fs::remove_file(archive).map_err(|error| error.to_string())?;
    }
    for entry in std::fs::read_dir(directory)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if is_page_file(&path) {
            std::fs::remove_file(path).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn finish_chapter_download(directory: &Path) -> Result<(), String> {
    std::fs::write(directory.join(".complete"), b"ok").map_err(|error| error.to_string())?;
    let marker = directory.join(".in-progress");
    if marker.exists() {
        std::fs::remove_file(marker).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn is_page_file(path: &Path) -> bool {
    let numbered = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            !stem.is_empty() && stem.chars().all(|character| character.is_ascii_digit())
        });
    let image = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(crate::media::is_image_extension);
    numbered && image
}

/// Keep favorite titles in the same case-insensitive alphabetical order as the
/// rest of the library so a newly added series lands in its place instead of at
/// the bottom of the list.
fn sort_bookmarks(bookmarks: &mut [Series]) {
    bookmarks.sort_by(|left, right| {
        natural_cmp(&left.title.to_lowercase(), &right.title.to_lowercase())
            .then_with(|| natural_cmp(&left.title, &right.title))
    });
}

fn load_bookmarks(path: &Path) -> Vec<Series> {
    let mut bookmarks = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .and_then(|entries| decode_saved_series(entries, "/provider").ok())
        .map(|(bookmarks, _)| bookmarks)
        .unwrap_or_default();
    sort_bookmarks(&mut bookmarks);
    bookmarks
}
fn log_error_message(message: &str) {
    crate::logger::error(message);
    crate::logger::write_stderr(message);
}

fn save_bookmarks(path: &Path, items: &[Series]) -> Result<(), String> {
    write_pretty_json(path, items).map_err(|error| {
        let message = localized_format!(
            "Impossible d’enregistrer les favoris : {error}",
            "Could not save bookmarks: {error}"
        );
        log_error_message(&message);
        message
    })
}

fn normalized_bookmarks_path(raw: &str) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(text(
            "Indique un emplacement pour le fichier de favoris",
            "Enter a location for the bookmarks file",
        )
        .into());
    }
    let path = PathBuf::from(raw);
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|error| {
                localized_format!(
                    "Impossible de résoudre le chemin : {error}",
                    "Could not resolve the path: {error}"
                )
            })?
            .join(path)
    };
    if path.file_name().is_none() {
        return Err(text(
            "L’emplacement des favoris doit être un fichier",
            "The bookmarks location must be a file",
        )
        .into());
    }
    Ok(path)
}

fn save_bookmarks_to_new_path(current: &[Series], path: &Path) -> Result<Vec<Series>, String> {
    if path.file_name().is_none() {
        return Err(text(
            "Choisis un chemin de fichier pour les favoris",
            "Choose a file path for bookmarks",
        )
        .into());
    }
    let mut merged = if path.exists() {
        let bytes = std::fs::read(path).map_err(|error| {
            localized_format!(
                "Impossible de lire le fichier choisi : {error}",
                "Could not read the selected file: {error}"
            )
        })?;
        serde_json::from_slice(&bytes)
            .and_then(|entries| decode_saved_series::<Series>(entries, "/provider"))
            .map(|(bookmarks, _)| bookmarks)
            .map_err(|error| {
                localized_format!(
                    "Le fichier choisi n’est pas un JSON de favoris valide : {error}",
                    "The selected file is not valid bookmarks JSON: {error}"
                )
            })?
    } else {
        Vec::new()
    };
    for series in current {
        if !merged.iter().any(|entry| entry.url == series.url) {
            merged.push(series.clone());
        }
    }
    sort_bookmarks(&mut merged);
    write_pretty_json(path, &merged).map_err(|error| {
        localized_format!(
            "Impossible d’enregistrer les favoris au nouvel emplacement : {error}",
            "Could not save bookmarks at the new location: {error}"
        )
    })?;
    Ok(merged)
}

struct ImagePageDownload<'a> {
    chapter_url: &'a str,
    pages: &'a [Url],
    output_directory: &'a Path,
    series_title: &'a str,
    chapter_title: &'a str,
    chapter_id: &'a str,
    provider_id: &'a str,
    export_cbz: bool,
    request_delay_ms: u64,
    referer: &'a str,
}

async fn download_image_pages(
    client: &Client,
    tx: &NotifySender,
    request: ImagePageDownload<'_>,
) -> Result<PathBuf, String> {
    let ImagePageDownload {
        chapter_url,
        pages,
        output_directory,
        series_title,
        chapter_title,
        chapter_id,
        provider_id,
        export_cbz,
        request_delay_ms,
        referer,
    } = request;
    if pages.is_empty() {
        return Err(text("Aucune page d’image trouvée", "No image pages found").into());
    }
    let chapter_directory = crate::archive::chapter_output_directory(
        output_directory,
        series_title,
        chapter_title,
        chapter_id,
    );
    let staging = staging_tempdir(export_cbz, output_directory)?;
    let directory = staging
        .as_ref()
        .map(|temporary| temporary.path().to_owned())
        .unwrap_or_else(|| chapter_directory.clone());
    begin_chapter_download(&directory)?;
    let _ = tx.send(Message::DownloadProgress(
        chapter_url.to_owned(),
        0,
        pages.len(),
    ));
    let options = crate::downloader::DownloadOptions {
        provider_label: provider_id,
        referer,
        user_agent: None,
        delay: Duration::from_millis(request_delay_ms),
        delay_first_page: true,
    };
    crate::downloader::download_pages(client, pages, &directory, &options, |done, total, _| {
        let _ = tx.send(Message::DownloadProgress(
            chapter_url.to_owned(),
            done,
            total,
        ));
    })
    .await
    .map_err(|error| error.to_string())?;
    if export_cbz {
        let archive = crate::archive::chapter_archive_path(&chapter_directory);
        crate::archive::publish_cbz(&directory, &archive, |target| {
            crate::archive::create_cbz_from_dir(&directory, target, series_title, chapter_title)
        })
        .map_err(|error| error.to_string())?;
        Ok(archive)
    } else {
        finish_chapter_download(&directory)?;
        Ok(directory)
    }
}

fn normalize_directory_input(raw: &str) -> Option<PathBuf> {
    let cleaned = raw.trim().trim_matches('"').trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(PathBuf::from(cleaned))
    }
}

fn previous_default_download_directory() -> PathBuf {
    dirs_next::download_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RustyNeko")
}

fn resolve_download_directory_with_defaults(
    preferences: &Preferences,
    previous_default: &Path,
    fallback_default: &Path,
) -> PathBuf {
    match normalize_directory_input(&preferences.download_directory) {
        Some(configured) if configured != previous_default => configured,
        _ => fallback_default.to_path_buf(),
    }
}

fn resolve_download_directory(preferences: &Preferences) -> PathBuf {
    resolve_download_directory_with_defaults(
        preferences,
        &previous_default_download_directory(),
        &default_download_directory(),
    )
}

fn preferences_path() -> PathBuf {
    crate::storage::config_root().join("preferences.json")
}

fn needs_first_run_setup(prefs_path: &Path, prefs: &Preferences) -> bool {
    if prefs.setup_completed {
        return false;
    }
    if normalize_directory_input(&prefs.download_directory).is_some() {
        return false;
    }
    !prefs_path.is_file() || normalize_directory_input(&prefs.download_directory).is_none()
}

fn load_preferences_from(path: &Path) -> Preferences {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_preferences_to(path: &Path, value: &Preferences) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| {
        localized_format!(
            "Impossible d’enregistrer les préférences : {error}",
            "Could not save settings: {error}"
        )
    })?;
    crate::theme::write_config_file(path, &bytes).map_err(|error| {
        localized_format!(
            "Impossible d’enregistrer les préférences : {error}",
            "Could not save settings: {error}"
        )
    })
}
#[cfg(target_os = "windows")]
fn send_desktop_notification(title: &str, body: &str) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let escape = |value: &str| value.replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $n = New-Object System.Windows.Forms.NotifyIcon; \
         $n.Icon = [System.Drawing.SystemIcons]::Information; \
         $n.BalloonTipIcon = [System.Windows.Forms.ToolTipIcon]::Info; \
         $n.BalloonTipTitle = '{}'; \
         $n.BalloonTipText = '{}'; \
         $n.Visible = $true; \
         $n.ShowBalloonTip(6000); \
         Start-Sleep -Seconds 7; \
         $n.Dispose()",
        escape(title),
        escape(body)
    );
    thread::spawn(move || {
        let _ = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    });
}

#[cfg(target_os = "linux")]
fn send_desktop_notification(title: &str, body: &str) {
    let title = title.to_owned();
    let body = body.to_owned();
    thread::spawn(move || {
        match std::process::Command::new("notify-send")
            .args(["--app-name=RustyNeko", "--", &title, &body])
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => {
                crate::logger::write_stderr(format!("notify-send exited with {status}"));
            }
            Err(error) => {
                crate::logger::write_stderr(format!(
                    "Could not send desktop notification: {error}"
                ));
            }
        }
    });
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn send_desktop_notification(_title: &str, _body: &str) {}

fn format_request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        text(
            "Délai d’attente dépassé (timeout réseau)",
            "The network request timed out",
        )
        .into()
    } else {
        error.to_string()
    }
}

fn check_http_response(response: reqwest::Response) -> Result<reqwest::Response, String> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        return Err(match retry {
            Some(delay) => localized_format!(
                "Rate limit (HTTP 429) — patienter {delay} s",
                "Rate limit (HTTP 429). Wait {delay} seconds."
            ),
            None => text(
                "Rate limit (HTTP 429) — trop de requêtes, réessaie dans un moment",
                "Rate limit (HTTP 429). Try again in a moment.",
            )
            .into(),
        });
    }
    Err(localized_format!(
        "Erreur HTTP {} ({})",
        "HTTP error {} ({})",
        status.as_u16(),
        status
            .canonical_reason()
            .unwrap_or(text("requête refusée", "request rejected"))
    ))
}

async fn read_text_with_gzip(response: reqwest::Response) -> Result<String, String> {
    let is_gzip = response
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));
    let bytes = response.bytes().await.map_err(format_request_error)?;
    if is_gzip {
        use std::io::Read as _;
        let mut decoder = flate2::read::GzDecoder::new(&bytes[..]);
        let mut out = String::new();
        decoder.read_to_string(&mut out).map_err(|e| {
            localized_format!(
                "Décompression gzip impossible : {e}",
                "Could not decompress gzip response: {e}"
            )
        })?;
        Ok(out)
    } else {
        String::from_utf8(bytes.to_vec()).map_err(|e| {
            localized_format!(
                "Encodage UTF-8 invalide : {e}",
                "Invalid UTF-8 encoding: {e}"
            )
        })
    }
}

fn local_cover_directory() -> PathBuf {
    static COVER_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    COVER_DIR
        .get_or_init(|| data_path().with_file_name("cover"))
        .clone()
}

fn local_cover_path(series: &Series) -> PathBuf {
    let filename = format!(
        "{}.webp",
        crate::archive::safe_path_component(&series.title, series.provider.id())
    );
    local_cover_directory().join(filename)
}

fn series_cover_directory(output_root: &Path, series: &Series) -> PathBuf {
    let default = output_root.join(crate::archive::safe_path_component(&series.title, "Manga"));
    if default.is_dir() {
        return default;
    }
    crate::archive::find_child_by_title(output_root, &series.title, true).unwrap_or(default)
}

/// Every manga folder to enrich with an AniList `ComicInfo.xml`.
///
/// Bookmarked series use their configured destination; remaining folders are
/// discovered under the default download root so unbookmarked downloads are
/// covered too.
fn collect_metadata_targets(
    output_root: &Path,
    bookmarks: &[Series],
    series_directories: &HashMap<String, String>,
) -> Vec<(String, PathBuf)> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for series in bookmarks {
        let root =
            resolve_series_output_directory(output_root, series_directories, Some(&series.url));
        let directory = series_cover_directory(&root, series);
        if directory_contains_chapters(&directory) && seen.insert(metadata_path_key(&directory)) {
            targets.push((series.title.clone(), directory));
        }
    }
    for (title, directory) in local_series_directories(output_root) {
        if seen.insert(metadata_path_key(&directory)) {
            targets.push((title, directory));
        }
    }
    targets.sort_by_key(|(title, _)| title.to_lowercase());
    targets
}

fn metadata_path_key(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_lowercase()
}

fn local_series_directories(output_root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(output_root) else {
        return Vec::new();
    };
    let mut series = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(title) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if title.starts_with('.') || !directory_contains_chapters(&path) {
            continue;
        }
        series.push((title.to_owned(), path));
    }
    series
}

fn directory_contains_chapters(directory: &Path) -> bool {
    fn scan(directory: &Path, depth: usize) -> bool {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return false;
        };
        let mut subdirectories = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_file() {
                if path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("cbz"))
                    || is_page_file(&path)
                {
                    return true;
                }
            } else if path.is_dir() && depth < 2 {
                subdirectories.push(path);
            }
        }
        subdirectories
            .iter()
            .any(|subdirectory| scan(subdirectory, depth + 1))
    }
    scan(directory, 0)
}

fn has_series_cover(directory: &Path) -> bool {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| {
            let path = entry.path();
            let is_cover = path
                .file_stem()
                .is_some_and(|stem| stem.eq_ignore_ascii_case("cover"));
            let is_image_or_extensionless = path.extension().is_none_or(|extension| {
                extension
                    .to_str()
                    .is_some_and(crate::media::is_image_extension)
            });
            is_cover && is_image_or_extensionless && path.is_file()
        })
}

fn copy_cover_to_series_folder(src: &Path, directory: &Path) -> Result<(), String> {
    if has_series_cover(directory) {
        return Ok(());
    }
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let bytes = std::fs::read(src).map_err(|error| error.to_string())?;
    let mut tmp = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
    use std::io::Write as _;
    tmp.write_all(&bytes).map_err(|error| error.to_string())?;
    if has_series_cover(directory) {
        return Ok(());
    }
    match tmp.persist_noclobber(directory.join("cover.webp")) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error.to_string()),
    }
}

fn series_cover_uri(series: &Series) -> Option<String> {
    let local = local_cover_path(series);
    if local.is_file() {
        return Some(format!(
            "file://{}",
            local.to_string_lossy().replace('\\', "/")
        ));
    }
    series.cover_url.as_deref().and_then(|raw| {
        if raw.starts_with("https://") {
            Some(raw.to_owned())
        } else if Path::new(raw).is_file() {
            Some(format!("file://{}", raw.replace('\\', "/")))
        } else {
            None
        }
    })
}

fn has_local_cover(series: &Series) -> bool {
    series
        .cover_url
        .as_deref()
        .is_some_and(|raw| !raw.starts_with("https://") && Path::new(raw).is_file())
        || local_cover_path(series).is_file()
}

fn encode_cover_webp(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let decoded = crate::media::decode_image_bytes(bytes)
        .map_err(|error| format!("Image de cover invalide : {error}"))?;
    let resized = if decoded.width() > 480 {
        decoded.resize(480, 720, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let mut out = std::io::Cursor::new(Vec::new());
    resized
        .write_to(&mut out, image::ImageFormat::WebP)
        .map_err(|error| format!("Encodage WebP impossible : {error}"))?;
    Ok(out.into_inner())
}

fn parse_anilist_cover_url(bytes: &[u8], wanted_title: &str) -> Result<Option<String>, String> {
    #[derive(Deserialize)]
    struct Response {
        data: Option<Data>,
    }
    #[derive(Deserialize)]
    struct Data {
        #[serde(rename = "Page")]
        page: Option<Page>,
    }
    #[derive(Deserialize)]
    struct Page {
        media: Vec<Media>,
    }
    #[derive(Deserialize)]
    struct Media {
        title: Option<Title>,
        #[serde(rename = "coverImage")]
        cover_image: Option<CoverImage>,
    }
    #[derive(Deserialize)]
    struct Title {
        romaji: Option<String>,
        english: Option<String>,
        native: Option<String>,
    }
    #[derive(Deserialize)]
    struct CoverImage {
        #[serde(rename = "extraLarge")]
        extra_large: Option<String>,
        large: Option<String>,
    }

    let parsed: Response = serde_json::from_slice(bytes)
        .map_err(|error| format!("Réponse AniList invalide : {error}"))?;
    let media = parsed
        .data
        .and_then(|d| d.page)
        .map(|p| p.media)
        .unwrap_or_default();
    let pick_url = |m: &Media| -> Option<String> {
        let cover = m.cover_image.as_ref()?;
        cover
            .extra_large
            .as_deref()
            .or(cover.large.as_deref())
            .filter(|url| url.starts_with("https://"))
            .map(str::to_owned)
    };
    let wanted = normalized_title(wanted_title);
    let exact = media
        .iter()
        .find(|m| {
            let matches_title = m.title.as_ref().is_some_and(|t| {
                [
                    t.romaji.as_deref(),
                    t.english.as_deref(),
                    t.native.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|candidate| normalized_title(candidate) == wanted)
            });
            matches_title && pick_url(m).is_some()
        })
        .and_then(pick_url);
    Ok(exact.or_else(|| media.iter().find_map(pick_url)))
}

async fn find_anilist_cover_url(
    client: &Client,
    series: &Series,
) -> Result<Option<String>, String> {
    if let Some(url) = series
        .cover_url
        .as_deref()
        .filter(|url| url.starts_with("https://"))
    {
        return Ok(Some(url.to_owned()));
    }
    let payload = serde_json::json!({
        "query": "query ($search: String) { Page(perPage: 5) { media(search: $search, type: MANGA) { title { romaji english native } coverImage { extraLarge large } } } }",
        "variables": { "search": series.title.trim() }
    });
    for attempt in 0..2 {
        let response = client
            .post("https://graphql.anilist.co")
            .header(header::ACCEPT, "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(format_request_error)?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt == 0 {
            let wait_secs = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(60)
                .clamp(1, 90);
            crate::logger::error(format!(
                "Rate limit AniList (HTTP 429) sur '{}', attente de {wait_secs}s avant nouvel essai",
                series.title
            ));
            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            continue;
        }
        let response = check_http_response(response)?;
        let bytes = response.bytes().await.map_err(format_request_error)?;
        return parse_anilist_cover_url(&bytes, &series.title);
    }
    Err("Rate limit AniList (HTTP 429)".into())
}

async fn download_and_save_cover_webp(
    client: &Client,
    cover_dir: &Path,
    series: &Series,
    cover_url: &str,
) -> Result<PathBuf, String> {
    let dest = local_cover_path(series);
    let resp = client
        .get(cover_url)
        .send()
        .await
        .map_err(format_request_error)?;
    let resp = check_http_response(resp)?;
    let bytes = resp.bytes().await.map_err(format_request_error)?;
    let webp = encode_cover_webp(&bytes)?;
    let mut tmp = tempfile::NamedTempFile::new_in(cover_dir).map_err(|e| e.to_string())?;
    use std::io::Write as _;
    tmp.write_all(&webp).map_err(|e| e.to_string())?;
    tmp.persist(&dest).map_err(|e| e.error.to_string())?;
    Ok(dest)
}

async fn cache_discovery_covers(client: &Client, series_list: &mut [Series], delay_ms: u64) {
    let cover_dir = local_cover_directory();
    if let Err(error) = std::fs::create_dir_all(&cover_dir) {
        let msg = format!("Impossible de créer le dossier cover : {error}");
        log_error_message(&msg);
        return;
    }
    let mut fetched_any = false;
    for series in series_list.iter_mut() {
        if has_local_cover(series) {
            series.cover_url = Some(local_cover_path(series).display().to_string());
            continue;
        }
        if fetched_any {
            tokio::time::sleep(Duration::from_millis(delay_ms.max(400))).await;
        }
        match find_anilist_cover_url(client, series).await {
            Ok(Some(cover_url)) => {
                fetched_any = true;
                match download_and_save_cover_webp(client, &cover_dir, series, &cover_url).await {
                    Ok(dest) => {
                        series.cover_url = Some(dest.display().to_string());
                    }
                    Err(error) => {
                        let msg = format!("Cover {} ({cover_url}) : {error}", series.title);
                        log_error_message(&msg);
                    }
                }
            }
            Ok(None) => {
                crate::logger::info(format!(
                    "Cover découverte introuvable sur AniList pour '{}'",
                    series.title
                ));
            }
            Err(error) => {
                let msg = format!("Recherche cover {} : {error}", series.title);
                log_error_message(&msg);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    client: &Client,
    job: Job,
    tx: &NotifySender,
    request_delay_ms: u64,
    mangadex_page_ms: u64,
    export_cbz: bool,
    output_directory: PathBuf,
    mangadex_lang: &str,
) -> Result<(), String> {
    let scan = matches!(&job, Job::Check { .. });
    let result: Result<Message, String> = async {
        match job {
            Job::Discover(source @ DiscoverySource::WeebCentral) => {
                tokio::time::sleep(Duration::from_millis(request_delay_ms.max(900))).await;
                let url = Url::parse(BASE).map_err(|error| error.to_string())?;
                let response = client
                    .get(url.clone())
                    .header(header::REFERER, BASE)
                    .send()
                    .await
                    .map_err(|error| error.to_string())?
                    .error_for_status()
                    .map_err(|error| error.to_string())?;
                let body = response.text().await.map_err(|error| error.to_string())?;
                let mut out = parse_discovery_response(&body, &url)?;
                out.truncate(DISCOVERY_CARD_LIMIT);
                cache_discovery_covers(client, &mut out, request_delay_ms).await;
                Ok(Message::Discovery(source, Ok(out)))
            }
            Job::Discover(source @ DiscoverySource::MangaDex) => {
                let mut series: Vec<Series> = mangadex::popular(
                    client,
                    DISCOVERY_CARD_LIMIT,
                    Duration::from_millis(request_delay_ms),
                )
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(mangadex_series)
                .collect();
                cache_discovery_covers(client, &mut series, request_delay_ms).await;
                Ok(Message::Discovery(source, Ok(series)))
            }
            Job::Search {
                id,
                provider,
                query,
            } => {
                let out = match provider {
                    Provider::WeebCentral => {
                        let url = Url::parse_with_params(
                            &format!("{BASE}/search/data"),
                            &[
                                ("text", query.as_str()),
                                ("sort", "Best Match"),
                                ("order", "Ascending"),
                                ("official", "Any"),
                                ("display_mode", "Full Display"),
                                ("limit", "32"),
                                ("offset", "0"),
                            ],
                        )
                        .map_err(|e| e.to_string())?;
                        let response = client
                            .get(url.clone())
                            .header(header::REFERER, format!("{BASE}/search"))
                            .header("hx-request", "true")
                            .header("hx-current-url", format!("{BASE}/search"))
                            .send()
                            .await
                            .map_err(format_request_error)?;
                        let response = check_http_response(response)?;
                        let body = response.text().await.map_err(|e| e.to_string())?;
                        connector::parse_search_results(&body, &url)
                            .map_err(|error| error.to_string())?
                            .into_iter()
                            .map(|manga| Series {
                                title: manga.title,
                                url: manga.url,
                                latest: String::new(),
                                provider,
                                cover_url: manga.cover_url,
                                latest_id: String::new(),
                            })
                            .collect()
                    }
                    Provider::MangaDex => mangadex::search(client, &query, 32)
                        .await
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .map(mangadex_series)
                        .collect(),
                    Provider::MangaPill => mangapill::search(client, &query, 32)
                        .await
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .map(|manga| Series {
                            title: manga.title,
                            url: manga.url.to_string(),
                            latest: String::new(),
                            provider,
                            cover_url: manga.cover_url.map(|url| url.to_string()),
                            latest_id: String::new(),
                        })
                        .collect(),
                    Provider::MangaDot => mangadot::search(client, &query, 32)
                        .await
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .map(|manga| Series {
                            title: manga.title,
                            url: manga.url.to_string(),
                            latest: String::new(),
                            provider,
                            cover_url: manga.cover_url.map(|url| url.to_string()),
                            latest_id: String::new(),
                        })
                        .collect(),
                };
                Ok(Message::Search(id, Ok(out)))
            }
            Job::Chapters {
                provider,
                series_url,
                series_title,
            }
            | Job::Check {
                provider,
                series_url,
                series_title,
            } => {
                let u = Url::parse(&series_url).map_err(|e| e.to_string())?;
                let series_id = provider.series_id_from_url(&u).ok_or_else(|| {
                    localized_format!(
                        "URL de série {} invalide",
                        "Invalid {} series URL",
                        provider.label()
                    )
                })?;
                let fetched = match provider {
                    Provider::WeebCentral => {
                        let list = u
                            .join(&format!("/series/{series_id}/full-chapter-list"))
                            .map_err(|e| e.to_string())?;
                        let response = client
                            .get(list.clone())
                            .header(header::REFERER, u.as_str())
                            .header(header::ACCEPT_ENCODING, "gzip")
                            .header("hx-request", "true")
                            .header("hx-current-url", u.as_str())
                            .send()
                            .await
                            .map_err(format_request_error)?;
                        let response = check_http_response(response)?;
                        let body = read_text_with_gzip(response).await?;
                        connector::parse_chapters(&body, &list)
                            .map_err(|error| error.to_string())?
                            .into_iter()
                            .map(|chapter| {
                                (
                                    Chapter {
                                        publication_date: chapter
                                            .published_at
                                            .as_deref()
                                            .and_then(parse_chapter_date),
                                        title: chapter.title,
                                        url: chapter.url.to_string(),
                                        downloaded: false,
                                        provider,
                                        scanlation_group_id: None,
                                        scanlation_group_name: None,
                                    },
                                    chapter.id,
                                )
                            })
                            .collect::<Vec<_>>()
                    }
                    Provider::MangaDex => {
                        let lang_opt = match mangadex_lang.trim() {
                            "" | "all" => None,
                            other => Some(other),
                        };
                        mangadex::list_chapters(client, &series_id, lang_opt)
                    }
                    .await
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .map(|chapter| {
                        let chapter_url = format!("https://mangadex.org/chapter/{}", chapter.id);
                        let chapter_title = chapter.display_title();
                        (
                            Chapter {
                                publication_date: chapter
                                    .published_at
                                    .as_deref()
                                    .and_then(parse_chapter_date)
                                    .or_else(|| {
                                        chapter.readable_at.as_deref().and_then(parse_chapter_date)
                                    }),
                                title: chapter_title,
                                url: chapter_url,
                                downloaded: false,
                                provider,
                                scanlation_group_id: chapter.scanlation_group_id,
                                scanlation_group_name: chapter.scanlation_group_name,
                            },
                            chapter.id,
                        )
                    })
                    .collect(),
                    Provider::MangaPill => mangapill::list_chapters(client, &series_url)
                        .await
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .map(|chapter| {
                            (
                                Chapter {
                                    publication_date: None,
                                    title: chapter.title,
                                    url: chapter.url.to_string(),
                                    downloaded: false,
                                    provider,
                                    scanlation_group_id: None,
                                    scanlation_group_name: None,
                                },
                                chapter.id,
                            )
                        })
                        .collect(),
                    Provider::MangaDot => mangadot::list_chapters(client, &series_url)
                        .await
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .map(|chapter| {
                            (
                                Chapter {
                                    publication_date: chapter
                                        .added_at
                                        .as_deref()
                                        .and_then(parse_chapter_date),
                                    title: chapter.title,
                                    url: chapter.url.to_string(),
                                    downloaded: false,
                                    provider,
                                    scanlation_group_id: chapter.scanlation_group_id,
                                    scanlation_group_name: chapter.scanlation_group_name,
                                },
                                chapter.id,
                            )
                        })
                        .collect(),
                };
                let mut download_index = crate::archive::SeriesDownloadIndex::new(
                    &output_directory,
                    provider.id(),
                    &series_id,
                    &series_title,
                );
                let out = fetched
                    .into_iter()
                    .map(|(mut chapter, chapter_id)| {
                        chapter.downloaded =
                            download_index.has_chapter(&chapter.title, &chapter_id);
                        chapter
                    })
                    .collect();
                Ok(Message::Chapters {
                    series_url,
                    output_directory,
                    scan,
                    chapters: out,
                })
            }
            Job::RefreshCovers { targets } => {
                let cover_dir = local_cover_directory();
                std::fs::create_dir_all(&cover_dir)
                    .map_err(|error| format!("Impossible de créer le dossier cover : {error}"))?;
                let total = targets.len();
                crate::logger::info(format!(
                    "RefreshCovers démarré : {total} manga(s) à traiter"
                ));
                let mut updated = 0usize;
                let mut skipped = 0usize;
                let mut errors = 0usize;
                let mut paths = Vec::new();
                let mut fetched_any = false;
                for (index, (series, series_output_root)) in targets.into_iter().enumerate() {
                    let series_directory = series_cover_directory(&series_output_root, &series);
                    if has_series_cover(&series_directory) {
                        let _ = tx.send(Message::CoverProgress(index + 1, total));
                        continue;
                    }
                    let cached_dest = local_cover_path(&series);
                    if cached_dest.is_file() {
                        match copy_cover_to_series_folder(&cached_dest, &series_directory) {
                            Ok(()) => {
                                updated += 1;
                                crate::logger::info(format!(
                                    "Cover copiée depuis le cache pour '{}' -> {}",
                                    series.title,
                                    series_directory.display()
                                ));
                                paths.push((series.url, cached_dest.display().to_string()));
                            }
                            Err(error) => {
                                errors += 1;
                                let msg = format!("Copie cover {} : {error}", series.title);
                                log_error_message(&msg);
                            }
                        }
                        let _ = tx.send(Message::CoverProgress(index + 1, total));
                        continue;
                    }
                    if fetched_any {
                        tokio::time::sleep(Duration::from_millis(request_delay_ms.max(2100))).await;
                    }
                    match find_anilist_cover_url(client, &series).await {
                        Ok(Some(cover_url)) => {
                            fetched_any = true;
                            match download_and_save_cover_webp(
                                client, &cover_dir, &series, &cover_url,
                            )
                            .await
                            {
                                Ok(dest) => {
                                    if let Err(error) =
                                        copy_cover_to_series_folder(&dest, &series_directory)
                                    {
                                        let msg = format!("Copie cover {} : {error}", series.title);
                                        log_error_message(&msg);
                                    }
                                    updated += 1;
                                    crate::logger::info(format!(
                                        "Cover téléchargée pour '{}' ({cover_url}) -> {}",
                                        series.title,
                                        dest.display()
                                    ));
                                    paths.push((series.url, dest.display().to_string()));
                                }
                                Err(error) => {
                                    errors += 1;
                                    let msg = format!("Cover {} ({cover_url}) : {error}", series.title);
                                    log_error_message(&msg);
                                }
                            }
                        }
                        Ok(None) => {
                            skipped += 1;
                            crate::logger::info(format!(
                                "Cover introuvable sur AniList pour '{}' (provider={}, url={})",
                                series.title,
                                series.provider.label(),
                                series.url
                            ));
                        }
                        Err(error) => {
                            errors += 1;
                            let msg = format!("Recherche cover {} : {error}", series.title);
                            log_error_message(&msg);
                        }
                    }
                    let _ = tx.send(Message::CoverProgress(index + 1, total));
                }
                crate::logger::info(format!(
                    "Covers mises à jour : {updated} téléchargée(s), {skipped} introuvable(s), {errors} erreur(s)"
                ));
                Ok(Message::CoversRefreshed {
                    updated,
                    skipped,
                    errors,
                    paths,
                })
            }
            Job::WriteMetadata { targets, token } => {
                let total = targets.len();
                crate::logger::info(format!(
                    "WriteMetadata démarré : {total} manga(s) à enrichir"
                ));
                let token = token.trim();
                let token = (!token.is_empty()).then_some(token);
                let pause_ms = if token.is_some() { 1000 } else { 2100 };
                let mut written = 0usize;
                let mut unmatched = 0usize;
                let mut errors = 0usize;
                for (index, (title, directory)) in targets.into_iter().enumerate() {
                    if index > 0 {
                        tokio::time::sleep(Duration::from_millis(pause_ms)).await;
                    }
                    let mut result = crate::anilist::search_media(client, &title, token).await;
                    if matches!(result, Ok(None)) && title.contains('_') {
                        let spaced = title.replace('_', " ");
                        result = crate::anilist::search_media(client, &spaced, token).await;
                    }
                    match result {
                        Ok(Some(media)) => {
                            let xml = crate::comic_info::from_anilist(&media);
                            match crate::comic_info::write_to_directory(&directory, &xml) {
                                Ok(path) => {
                                    written += 1;
                                    crate::logger::info(format!(
                                        "ComicInfo.xml écrit pour '{}' (AniList #{}) -> {}",
                                        media.display_title(),
                                        media.id,
                                        path.display()
                                    ));
                                }
                                Err(error) => {
                                    errors += 1;
                                    log_error_message(&format!(
                                        "ComicInfo.xml {title} : {error}"
                                    ));
                                }
                            }
                        }
                        Ok(None) => {
                            unmatched += 1;
                            crate::logger::info(format!(
                                "Aucune correspondance AniList pour '{title}'"
                            ));
                        }
                        Err(error) => {
                            errors += 1;
                            log_error_message(&format!(
                                "Métadonnées AniList {title} : {error}"
                            ));
                        }
                    }
                    let _ = tx.send(Message::MetadataProgress(index + 1, total));
                }
                crate::logger::info(format!(
                    "Métadonnées AniList : {written} ComicInfo.xml écrit(s), {unmatched} introuvable(s), {errors} erreur(s)"
                ));
                Ok(Message::MetadataWritten {
                    written,
                    unmatched,
                    errors,
                })
            }
            Job::EmbedMetadata { targets, token } => {
                let total = targets.len();
                crate::logger::info(format!(
                    "EmbedMetadata démarré : {total} manga(s) à traiter"
                ));
                let token = token.trim();
                let token = (!token.is_empty()).then_some(token);
                let pause_ms = if token.is_some() { 1000 } else { 2100 };
                let mut embedded = 0usize;
                let mut unchanged = 0usize;
                let mut errors = 0usize;
                let mut unmatched = 0usize;
                let mut fetched_any = false;
                for (index, (title, directory)) in targets.into_iter().enumerate() {
                    let sidecar = directory.join(crate::comic_info::FILE_NAME);
                    let xml = match std::fs::read_to_string(&sidecar) {
                        Ok(xml) if xml.contains("<ComicInfo") => Some(xml),
                        _ => {
                            if fetched_any {
                                tokio::time::sleep(Duration::from_millis(pause_ms)).await;
                            }
                            fetched_any = true;
                            let mut result =
                                crate::anilist::search_media(client, &title, token).await;
                            if matches!(result, Ok(None)) && title.contains('_') {
                                let spaced = title.replace('_', " ");
                                result =
                                    crate::anilist::search_media(client, &spaced, token).await;
                            }
                            match result {
                                Ok(Some(media)) => {
                                    let xml = crate::comic_info::from_anilist(&media);
                                    match crate::comic_info::write_to_directory(&directory, &xml) {
                                        Ok(_) => Some(xml),
                                        Err(error) => {
                                            errors += 1;
                                            log_error_message(&format!(
                                                "ComicInfo.xml {title} : {error}"
                                            ));
                                            None
                                        }
                                    }
                                }
                                Ok(None) => {
                                    unmatched += 1;
                                    crate::logger::info(format!(
                                        "Aucune correspondance AniList pour '{title}'"
                                    ));
                                    None
                                }
                                Err(error) => {
                                    errors += 1;
                                    log_error_message(&format!(
                                        "Métadonnées AniList {title} : {error}"
                                    ));
                                    None
                                }
                            }
                        }
                    };
                    if let Some(xml) = xml {
                        let archives = crate::comic_info::cbz_archives(&directory);
                        if archives.is_empty() {
                            unchanged += 1;
                        }
                        for archive in archives {
                            match crate::comic_info::embed_in_cbz(&archive, &xml) {
                                Ok(true) => {
                                    embedded += 1;
                                    crate::logger::info(format!(
                                        "ComicInfo.xml intégré dans {}",
                                        archive.display()
                                    ));
                                }
                                Ok(false) => unchanged += 1,
                                Err(error) => {
                                    errors += 1;
                                    log_error_message(&format!(
                                        "Intégration {} : {error}",
                                        archive.display()
                                    ));
                                }
                            }
                        }
                    }
                    let _ = tx.send(Message::EmbedProgress(index + 1, total));
                }
                crate::logger::info(format!(
                    "Intégration ComicInfo.xml : {embedded} CBZ mis à jour, {unchanged} déjà à jour, {unmatched} sans métadonnées, {errors} erreur(s)"
                ));
                Ok(Message::MetadataEmbedded {
                    embedded,
                    unchanged,
                    errors,
                    unmatched,
                })
            }
            Job::Download {
                provider,
                url: chapter,
                series_url: _,
                series_title,
                chapter_title,
                scanlation_group_id,
                scanlation_group_name,
            } => {
                let u = Url::parse(&chapter).map_err(|e| e.to_string())?;
                let saved_path = match provider {
                    Provider::WeebCentral => {
                        if connector::chapter_id_from_url(&u).is_none() {
                            return Err(text(
                                "URL de chapitre WeebCentral invalide",
                                "Invalid WeebCentral chapter URL",
                            )
                            .into());
                        }
                        let mut images = u.clone();
                        images
                            .path_segments_mut()
                            .map_err(|_| text("URL invalide", "Invalid URL").to_string())?
                            .pop_if_empty()
                            .push("images");
                        images.set_query(Some(
                            "is_prev=False&current_page=1&reading_style=long_strip",
                        ));
                        let response = client
                            .get(images)
                            .header(header::REFERER, u.as_str())
                            .send()
                            .await
                            .map_err(format_request_error)?;
                        let response = check_http_response(response)?;
                        let body = response.text().await.map_err(|e| e.to_string())?;
                        let urls = connector::parse_image_urls(&body, &u)
                            .map_err(|error| error.to_string())?;
                        let chapter_id = connector::chapter_id_from_url(&u).unwrap();
                        let chapter_directory = crate::archive::chapter_output_directory(
                            &output_directory,
                            &series_title,
                            &chapter_title,
                            &chapter_id,
                        );
                        let staging = staging_tempdir(export_cbz, &output_directory)?;
                        let dir = staging
                            .as_ref()
                            .map(|directory| directory.path().to_owned())
                            .unwrap_or_else(|| chapter_directory.clone());
                        begin_chapter_download(&dir)?;
                        let _ = tx.send(Message::DownloadProgress(chapter.clone(), 0, urls.len()));
                        let options = crate::downloader::DownloadOptions {
                            provider_label: "WeebCentral",
                            referer: u.as_str(),
                            user_agent: None,
                            delay: Duration::ZERO,
                            delay_first_page: false,
                        };
                        crate::downloader::download_pages(
                            client,
                            &urls,
                            &dir,
                            &options,
                            |done, total, _| {
                                let _ = tx.send(Message::DownloadProgress(
                                    chapter.clone(),
                                    done,
                                    total,
                                ));
                            },
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                        let saved_path = if export_cbz {
                            let output = crate::archive::chapter_archive_path(&chapter_directory);
                            crate::archive::publish_cbz(&dir, &output, |target| {
                                crate::archive::create_cbz_from_dir(
                                    &dir,
                                    target,
                                    &series_title,
                                    &chapter_title,
                                )
                            })
                            .map_err(|e| e.to_string())?;
                            output
                        } else {
                            dir.clone()
                        };
                        if !export_cbz {
                            finish_chapter_download(&dir)?;
                        }
                        saved_path
                    }
                    Provider::MangaDex => {
                        let chapter_id = provider.chapter_id_from_url(&u).ok_or_else(|| {
                            text(
                                "URL de chapitre MangaDex invalide",
                                "Invalid MangaDex chapter URL",
                            )
                            .to_owned()
                        })?;
                        let pages = mangadex::chapter_pages(client, &chapter_id)
                            .await
                            .map_err(|error| error.to_string())?;
                        let chapter_directory = crate::archive::chapter_output_directory(
                            &output_directory,
                            &series_title,
                            &chapter_title,
                            &chapter_id,
                        );
                        let staging = staging_tempdir(export_cbz, &output_directory)?;
                        let dir = staging
                            .as_ref()
                            .map(|directory| directory.path().to_owned())
                            .unwrap_or_else(|| chapter_directory.clone());
                        begin_chapter_download(&dir)?;
                        let _ = tx.send(Message::DownloadProgress(chapter.clone(), 0, pages.len()));
                        let options = crate::downloader::DownloadOptions {
                            provider_label: "MangaDex",
                            referer: "",
                            user_agent: Some("RustyNeko/0.1 (native manga client)"),
                            delay: Duration::from_millis(mangadex_page_ms),
                            delay_first_page: true,
                        };
                        crate::downloader::download_pages(
                            client,
                            &pages,
                            &dir,
                            &options,
                            |done, total, _| {
                                let _ = tx.send(Message::DownloadProgress(
                                    chapter.clone(),
                                    done,
                                    total,
                                ));
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                        let metadata = serde_json::json!({
                            "provider": "mangadex",
                            "chapter_id": &chapter_id,
                            "scanlation_group_id": &scanlation_group_id,
                            "scanlation_group_name": &scanlation_group_name,
                            "credit": &chapter_title,
                        });
                        tokio::fs::write(
                            dir.join(".mangadex.json"),
                            serde_json::to_vec_pretty(&metadata)
                                .map_err(|error| error.to_string())?,
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                        let saved_path = if export_cbz {
                            let output = crate::archive::chapter_archive_path(&chapter_directory);
                            let metadata_title = scanlation_group_id
                                .as_deref()
                                .map(|group_id| {
                                    format!("{chapter_title} [MangaDex group UUID: {group_id}]")
                                })
                                .unwrap_or_else(|| chapter_title.clone());
                            crate::archive::publish_cbz(&dir, &output, |target| {
                                crate::archive::create_cbz_from_dir(
                                    &dir,
                                    target,
                                    &series_title,
                                    &metadata_title,
                                )
                            })
                            .map_err(|error| error.to_string())?;
                            output
                        } else {
                            dir.clone()
                        };
                        if !export_cbz {
                            finish_chapter_download(&dir)?;
                        }
                        saved_path
                    }
                    Provider::MangaPill => {
                        let chapter_id = provider.chapter_id_from_url(&u).ok_or_else(|| {
                            text(
                                "URL de chapitre MangaPill invalide",
                                "Invalid MangaPill chapter URL",
                            )
                            .to_owned()
                        })?;
                        let pages = mangapill::page_urls(client, u.as_str())
                            .await
                            .map_err(|error| error.to_string())?;
                        download_image_pages(
                            client,
                            tx,
                            ImagePageDownload {
                                chapter_url: &chapter,
                                pages: &pages,
                                output_directory: &output_directory,
                                series_title: &series_title,
                                chapter_title: &chapter_title,
                                chapter_id: &chapter_id,
                                provider_id: provider.id(),
                                export_cbz,
                                request_delay_ms: request_delay_ms.max(900),
                                referer: u.as_str(),
                            },
                        )
                        .await?
                    }
                    Provider::MangaDot => {
                        let chapter_id = provider.chapter_id_from_url(&u).ok_or_else(|| {
                            text(
                                "URL de chapitre MangaDot invalide",
                                "Invalid MangaDot chapter URL",
                            )
                            .to_owned()
                        })?;
                        let pages = mangadot::page_urls(client, u.as_str())
                            .await
                            .map_err(|error| error.to_string())?;
                        download_image_pages(
                            client,
                            tx,
                            ImagePageDownload {
                                chapter_url: &chapter,
                                pages: &pages,
                                output_directory: &output_directory,
                                series_title: &series_title,
                                chapter_title: &chapter_title,
                                chapter_id: &chapter_id,
                                provider_id: provider.id(),
                                export_cbz,
                                request_delay_ms: request_delay_ms.max(900),
                                referer: u.as_str(),
                            },
                        )
                        .await?
                    }
                };
                Ok(Message::Downloaded {
                    path: saved_path.display().to_string(),
                    chapter_url: chapter,
                })
            }
        }
    }
    .await;
    let message = result?;
    tx.send(message).map_err(|e| e.to_string())
}

#[cfg(test)]
mod download_detection_tests {
    use super::*;

    #[test]
    fn chapter_date_accepts_source_timestamps_and_keeps_their_calendar_day() {
        let expected = chrono::NaiveDate::from_ymd_opt(2026, 12, 6);
        assert_eq!(parse_chapter_date("2026-12-06T17:34:03.020Z"), expected);
        assert_eq!(parse_chapter_date("2026-12-06T00:01:00+09:00"), expected);
        assert_eq!(parse_chapter_date("2026-12-06 17:34:03+00"), expected);
        assert_eq!(parse_chapter_date("2026-02-31T17:34:03Z"), None);
        assert_eq!(parse_chapter_date("unknown"), None);
    }

    fn control_position(frame: &egui::FullOutput, label: &str) -> egui::Pos2 {
        frame
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) if shape.galley.text() == label => {
                    Some(shape.pos + shape.galley.rect.center().to_vec2())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected visible control: {label}"))
    }

    #[test]
    fn connector_controls_submit_with_enter_and_click_while_chapters_load() {
        let ctx = egui::Context::default();
        let mut app = App::new();
        set_language(Language::French);
        let (jobs, requests) = mpsc::channel();
        let (responses, rx) = mpsc::channel();
        app.search_jobs = jobs;
        app.rx = rx;
        app.section = 1;
        app.bookmark_filter = "my favorites".into();
        app.busy = true;

        let render = |app: &mut App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(380.0, 360.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.search_controls(ui));
                },
            )
        };
        let click = |app: &mut App, pos: egui::Pos2| {
            for pressed in [true, false] {
                render(
                    app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        let initial = render(&mut app, Vec::new());
        click(&mut app, control_position(&initial, "Connecteurs"));
        let connector_mode = render(&mut app, Vec::new());
        click(
            &mut app,
            control_position(&connector_mode, "Rechercher un manga…"),
        );
        render(&mut app, vec![egui::Event::Text("Berserk".into())]);
        render(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let Job::Search {
            id: first,
            provider: Provider::WeebCentral,
            query,
        } = requests.try_recv().unwrap()
        else {
            panic!("expected WeebCentral search");
        };
        assert_eq!(query, "Berserk");

        app.select_search_provider(Provider::MangaDex);
        let manga_dex = render(&mut app, Vec::new());
        click(
            &mut app,
            control_position(&manga_dex, "Rechercher sur MangaDex"),
        );
        let Job::Search {
            id: second,
            provider: Provider::MangaDex,
            query,
        } = requests.try_recv().unwrap()
        else {
            panic!("expected MangaDex search");
        };
        assert_eq!(query, "Berserk");
        let frame = render(&mut app, Vec::new());
        click(&mut app, control_position(&frame, "Favoris"));
        assert_eq!(app.bookmark_filter, "my favorites");
        assert_eq!(app.query, "Berserk");

        responses
            .send(Message::Search(first, Err("outdated error".into())))
            .unwrap();
        responses
            .send(Message::Search(first, Ok(Vec::new())))
            .unwrap();
        app.poll();
        assert_eq!(app.pending_search, Some(second));
        assert!(app.search_error.is_none());
        responses
            .send(Message::Search(second, Ok(Vec::new())))
            .unwrap();
        app.poll();
        assert!(app.pending_search.is_none());
        assert!(app.results.is_empty());
        assert!(app.busy);
    }

    #[test]
    fn manual_discovery_refresh_uses_fresh_cache_until_a_new_result_arrives() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("discovery.json");
        let mut app = App::new();
        let (jobs, requests) = mpsc::channel();
        app.discovery_jobs = jobs;
        let series = mangadex_series(mangadex::MangaResult {
            id: "801513ba-a712-498c-8f57-cae55b38cc92".into(),
            title: "Berserk".into(),
        });
        app.discoveries[DiscoverySource::MangaDex as usize].finish(Ok(vec![series]), &path);
        let row = &mut app.discoveries[DiscoverySource::MangaDex as usize];
        assert!(!row.take_initial_refresh(SystemTime::now()));
        assert!(DiscoveryRow::default().take_initial_refresh(SystemTime::now()));
        assert!(
            DiscoveryRow::load(&path).take_initial_refresh(SystemTime::now() + DISCOVERY_CACHE_TTL)
        );
        app.refresh_discovery(DiscoverySource::MangaDex);
        app.refresh_discovery(DiscoverySource::MangaDex);
        assert!(matches!(
            requests.try_recv(),
            Ok(Job::Discover(DiscoverySource::MangaDex))
        ));
        assert!(requests.try_recv().is_err());
        assert!(!app.discoveries[DiscoverySource::WeebCentral as usize].pending);
        let row = &mut app.discoveries[DiscoverySource::MangaDex as usize];
        row.finish(Err("offline".into()), &path);
        assert!(!row.pending);
        assert_eq!(row.error.as_deref(), Some("offline"));
        row.finish(Ok(Vec::new()), &path);
        assert_eq!(row.cache.as_ref().unwrap().series[0].title, "Berserk");
        assert_eq!(
            DiscoveryRow::load(&path).cache.unwrap().series[0].title,
            "Berserk"
        );
    }

    #[test]
    fn discovery_cards_open_their_series_in_the_library() {
        let mut app = App::new();
        let (jobs, requests) = mpsc::channel();
        app.jobs = jobs;
        for source in [DiscoverySource::WeebCentral, DiscoverySource::MangaDex] {
            let provider = source.provider();
            let url = match source {
                DiscoverySource::WeebCentral => {
                    "https://weebcentral.com/series/01J76XY7EF75DJNQCV04HTPDZK/Berserk"
                }
                DiscoverySource::MangaDex => {
                    "https://mangadex.org/title/801513ba-a712-498c-8f57-cae55b38cc92"
                }
            };
            app.discoveries[source as usize].cache = Some(DiscoveryCache {
                fetched_at: SystemTime::now(),
                series: vec![Series {
                    title: "Berserk".into(),
                    url: url.into(),
                    latest: String::new(),
                    provider,
                    cover_url: None,
                    latest_id: String::new(),
                }],
            });
            let ctx = egui::Context::default();
            let render = |app: &mut App, events| {
                ctx.run(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .show(ctx, |ui| app.discovery_carousel(ui, source));
                    },
                )
            };
            app.section = 0;
            let position = control_position(&render(&mut app, Vec::new()), "Ouvrir");
            for pressed in [true, false] {
                render(
                    &mut app,
                    vec![
                        egui::Event::PointerMoved(position),
                        egui::Event::PointerButton {
                            pos: position,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert_eq!(app.section, 1);
            assert!(matches!(
                requests.try_recv(),
                Ok(Job::Chapters { provider: selected, series_url, .. })
                    if selected == provider && series_url == url
            ));
        }
    }

    #[test]
    fn chapter_sort_cycles_and_preserves_connector_order() {
        let chapters = ["Chapter 10", "Epilogue", "Chapter 2"].map(|title| Chapter {
            publication_date: None,
            title: title.into(),
            url: String::new(),
            downloaded: false,
            provider: Provider::WeebCentral,
            scanlation_group_id: None,
            scanlation_group_name: None,
        });
        let mut order = ChapterOrder::default();
        for expected in [
            ["Chapter 10", "Epilogue", "Chapter 2"],
            ["Chapter 2", "Epilogue", "Chapter 10"],
            ["Chapter 2", "Chapter 10", "Epilogue"],
            ["Epilogue", "Chapter 10", "Chapter 2"],
        ] {
            let mut display = [&chapters[0], &chapters[1], &chapters[2]];
            order.apply(&mut display);
            assert_eq!(display.map(|chapter| chapter.title.as_str()), expected);
            order = order.next();
        }
        assert!(order == ChapterOrder::Connector);
    }

    #[test]
    fn interface_language_is_persisted_and_legacy_settings_default_to_english() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new();
        app.preferences_path = dir.path().join("preferences.json");
        std::fs::write(&app.preferences_path, "{}").unwrap();
        assert_eq!(
            load_preferences_from(&app.preferences_path).language,
            Language::English
        );
        app.select_language(Language::English);
        assert_eq!(app.status, "Language saved");
        assert_eq!(
            load_preferences_from(&app.preferences_path).language,
            Language::English
        );
        assert_eq!(
            search_job(0, Provider::WeebCentral, "").err().unwrap(),
            "Enter a title to search"
        );
        app.select_language(Language::French);
        assert_eq!(app.status, "Langue enregistrée");
        assert_eq!(
            load_preferences_from(&app.preferences_path).language,
            Language::French
        );
    }

    #[test]
    fn search_job_trims_the_query_and_preserves_the_selected_source() {
        match search_job(0, Provider::MangaPill, "  Berserk  ").unwrap() {
            Job::Search {
                provider, query, ..
            } => {
                assert_eq!(provider, Provider::MangaPill);
                assert_eq!(query, "Berserk");
            }
            _ => panic!("expected a search job"),
        }
    }

    #[test]
    fn empty_search_query_returns_a_visible_validation_message() {
        assert!(matches!(
            search_job(0, Provider::WeebCentral, "  "),
            Err(error) if error == "Enter a title to search"
        ));
    }

    #[test]
    fn connector_delays_are_independent_and_keep_the_mangadex_minimum() {
        let delays = ConnectorDelays {
            weebcentral_ms: 2200,
            mangadex_ms: 900,
            mangapill_ms: 3500,
            ..ConnectorDelays::default()
        };
        assert_eq!(delays.for_provider(Provider::WeebCentral), 2200);
        assert_eq!(delays.for_provider(Provider::MangaDex), 1600);
        assert_eq!(delays.for_provider(Provider::MangaPill), 3500);
        assert_eq!(delays.for_provider(Provider::MangaDot), 1200);
        assert_eq!(
            ConnectorDelays::default().for_provider(Provider::WeebCentral),
            2500
        );
        assert_eq!(
            ConnectorDelays {
                weebcentral_ms: 0,
                ..ConnectorDelays::default()
            }
            .for_provider(Provider::WeebCentral),
            0
        );
    }

    #[test]
    fn legacy_global_delay_migrates_to_each_connector() {
        let preferences: Preferences = serde_json::from_str(
            r#"{"request_delay_ms":2400,"export_cbz":true,"download_directory":""}"#,
        )
        .unwrap();
        let delays = preferences.effective_connector_delays();
        assert_eq!(delays.for_provider(Provider::WeebCentral), 2400);
        assert_eq!(delays.for_provider(Provider::MangaDex), 2400);
        assert_eq!(delays.for_provider(Provider::MangaPill), 2400);
        assert_eq!(delays.for_provider(Provider::MangaDot), 2400);
    }

    #[test]
    fn desktop_preferences_use_defaults_then_legacy_then_connector_delays() {
        assert_eq!(
            Preferences::default().effective_connector_delays(),
            ConnectorDelays::default()
        );
        let empty: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(
            empty.effective_connector_delays(),
            ConnectorDelays::default()
        );
        let explicit: Preferences = serde_json::from_str(
            r#"{"request_delay_ms":2400,"connector_delays":{"weebcentral_ms":0,"mangadex_page_ms":750}}"#,
        )
        .unwrap();
        assert_eq!(
            explicit.effective_connector_delays(),
            ConnectorDelays {
                weebcentral_ms: 0,
                mangadex_page_ms: 750,
                ..ConnectorDelays::default()
            }
        );
    }

    #[test]
    fn search_input_submits_the_typed_query_once_on_enter() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 500.0));
        let mut query = String::new();
        let mut input_rect = egui::Rect::NOTHING;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    input_rect = search_input(ui, &mut query).rect;
                });
            },
        );

        let pointer = input_rect.center();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pointer),
                    egui::Event::PointerButton {
                        pos: pointer,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    search_input(ui, &mut query);
                });
            },
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerButton {
                        pos: pointer,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::default(),
                    },
                    egui::Event::Text("Berserk".into()),
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    search_input(ui, &mut query);
                });
            },
        );

        assert_eq!(query, "Berserk");

        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut jobs = Vec::new();
        for events in [vec![enter.clone()], Vec::new(), vec![enter]] {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if search_submitted_by_keyboard(&search_input(ui, &mut query)) {
                            jobs.push(search_job(0, Provider::WeebCentral, &query).unwrap());
                        }
                    });
                },
            );
        }
        assert!(matches!(
            jobs.as_slice(),
            [Job::Search { provider: Provider::WeebCentral, query, .. }] if query == "Berserk"
        ));
    }

    #[test]
    fn changing_bookmark_file_merges_existing_entries_without_duplicates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("library.json");
        let existing = Series {
            title: "Berserk".into(),
            url: "https://weebcentral.com/series/01BERSERK/Berserk".into(),
            latest: "Chapter 1".into(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: "CH1".into(),
        };
        write_cache_json(&path, std::slice::from_ref(&existing)).unwrap();
        let current = [
            existing.clone(),
            Series {
                title: "Galaxias".into(),
                url: "https://weebcentral.com/series/01GALAXIAS/Galaxias".into(),
                latest: "À vérifier".into(),
                provider: Provider::WeebCentral,
                cover_url: None,
                latest_id: String::new(),
            },
        ];

        let merged = save_bookmarks_to_new_path(&current, &path).unwrap();

        assert_eq!(merged.len(), 2);
        assert_eq!(load_bookmarks(&path).len(), 2);
        assert_eq!(
            normalized_bookmarks_path(path.to_str().unwrap()).unwrap(),
            path
        );
    }

    #[test]
    fn changing_bookmark_file_preserves_invalid_destination() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("invalid.json");
        std::fs::write(&path, b"not json").unwrap();
        let current = Series {
            title: "Berserk".into(),
            url: "https://weebcentral.com/series/01BERSERK/Berserk".into(),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        };

        assert!(save_bookmarks_to_new_path(&[current], &path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"not json");
    }

    fn bookmark_series(title: &str) -> Series {
        Series {
            title: title.into(),
            url: format!("https://weebcentral.com/series/01{}/{}", title.len(), title),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        }
    }

    fn bookmark_titles(items: &[Series]) -> Vec<&str> {
        items.iter().map(|item| item.title.as_str()).collect()
    }

    #[test]
    fn favorites_are_loaded_and_kept_in_alphabetical_order() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bookmarks.json");
        write_cache_json(
            &path,
            &[
                bookmark_series("Zom 100"),
                bookmark_series("Berserk"),
                bookmark_series("after God"),
            ],
        )
        .unwrap();

        let loaded = load_bookmarks(&path);
        assert_eq!(
            bookmark_titles(&loaded),
            vec!["after God", "Berserk", "Zom 100"]
        );

        let mut app = App::new();
        app.bookmarks_path = path.clone();
        app.bookmarks = loaded;
        app.bookmark(&bookmark_series("Chainsaw Man"));

        assert_eq!(
            bookmark_titles(&app.bookmarks),
            vec!["after God", "Berserk", "Chainsaw Man", "Zom 100"]
        );
        assert_eq!(
            bookmark_titles(&load_bookmarks(&path)),
            vec!["after God", "Berserk", "Chainsaw Man", "Zom 100"],
            "the alphabetical order must be persisted to disk"
        );
    }

    #[test]
    fn failed_bookmark_save_rolls_back_and_reports_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("not-a-directory");
        std::fs::write(&blocker, b"blocked").unwrap();
        let mut app = App::new();
        app.bookmarks.clear();
        app.bookmarks_path = blocker.join("bookmarks.json");
        app.status.clear();

        app.bookmark(&bookmark_series("Berserk"));

        assert!(
            app.bookmarks.is_empty(),
            "a failed save must be rolled back"
        );
        assert!(
            !app.status.is_empty(),
            "the user must see that the favorites could not be saved"
        );
    }

    #[test]
    fn successful_discovery_cache_expires_after_24_hours() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let fetched_at = now - Duration::from_secs(23 * 60 * 60 + 59 * 60);
        assert_eq!(
            remaining_discovery_cache_ttl(Some(fetched_at), now),
            Duration::from_secs(60)
        );
        assert_eq!(
            remaining_discovery_cache_ttl(Some(now - DISCOVERY_CACHE_TTL), now),
            Duration::ZERO
        );
        assert_eq!(remaining_discovery_cache_ttl(None, now), Duration::ZERO);
    }

    #[test]
    fn first_favorite_scan_starts_soon_then_respects_the_24_hour_interval() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        assert_eq!(
            remaining_favorite_scan_delay(None, now),
            Duration::from_secs(30)
        );
        assert_eq!(
            remaining_favorite_scan_delay(
                Some(now - Duration::from_secs(23 * 60 * 60 + 59 * 60)),
                now,
            ),
            Duration::from_secs(60)
        );
        assert_eq!(
            remaining_favorite_scan_delay(Some(now - FAVORITE_SCAN_INTERVAL), now),
            Duration::ZERO
        );
        assert_eq!(
            remaining_favorite_scan_delay(Some(now + Duration::from_secs(60)), now),
            FAVORITE_SCAN_INTERVAL
        );
    }

    #[test]
    fn failed_favorite_scan_does_not_count_as_a_successful_check() {
        assert!(scan_succeeded(0));
        assert!(!scan_succeeded(1));
        assert!(!scan_succeeded(5));
    }

    #[test]
    fn desktop_only_polls_again_while_background_work_is_active() {
        assert!(!background_poll_needed(false, false, false, 0, false));
        assert!(background_poll_needed(true, false, false, 0, false));
        assert!(background_poll_needed(false, true, false, 0, false));
        assert!(background_poll_needed(false, false, true, 0, false));
        assert!(background_poll_needed(false, false, false, 1, false));
        assert!(background_poll_needed(false, false, false, 0, true));
    }

    #[test]
    fn idle_ui_wakes_at_the_next_automatic_scan_deadline() {
        let now = Instant::now();
        assert_eq!(
            next_ui_repaint_delay(now, now + Duration::from_secs(90), false),
            Duration::from_secs(90)
        );
        assert_eq!(
            next_ui_repaint_delay(now, now - Duration::from_secs(1), false),
            Duration::ZERO
        );
        assert_eq!(
            next_ui_repaint_delay(now, now + Duration::from_secs(90), true),
            Duration::from_millis(120)
        );
    }

    #[test]
    fn new_chapter_summary_reports_count_and_low_to_high_range() {
        let chapters = (11..=20)
            .rev()
            .map(|number| Chapter {
                publication_date: None,
                title: format!("Chapter {number}"),
                url: format!("https://weebcentral.com/chapters/{number}"),
                downloaded: false,
                provider: Provider::WeebCentral,
                scanlation_group_id: None,
                scanlation_group_name: None,
            })
            .collect::<Vec<_>>();
        let missing = chapters.iter().collect::<Vec<_>>();
        assert_eq!(missing_chapter_summary(&missing), "Chapter 11-Chapter 20");
    }

    #[test]
    fn notification_unread_state_and_last_scan_time_persist() {
        let root = tempfile::tempdir().unwrap();
        let unread_path = root.path().join("notifications-state.json");
        let checked_path = root.path().join("last-chapter-check.json");
        save_notifications_unread(&unread_path, true).unwrap();
        assert!(load_notifications_unread(&unread_path, false));
        save_notifications_unread(&unread_path, false).unwrap();
        assert!(!load_notifications_unread(&unread_path, true));

        let checked_at = SystemTime::now();
        save_last_scan(&checked_path, Some(checked_at)).unwrap();
        assert_eq!(load_last_scan(&checked_path), Some(checked_at));
    }

    #[test]
    fn marking_remote_chapter_read_updates_the_matching_local_resume_entry() {
        let chapter = Chapter {
            publication_date: None,
            title: "Chapter 11".into(),
            url: "https://weebcentral.com/chapters/01ABC".into(),
            downloaded: true,
            provider: Provider::WeebCentral,
            scanlation_group_id: None,
            scanlation_group_name: None,
        };
        let local = vec![(
            "GALAXIAS/Chapter 11".into(),
            "GALAXIAS".into(),
            "Chapter 11".into(),
            PathBuf::new(),
            20,
        )];
        let mut progress = ProgressStore::default();
        set_chapter_read(&mut progress, &chapter, "GALAXIAS", &local, true);
        assert!(progress.is_read(&chapter_read_key(&chapter)));
        assert!(progress.is_read("GALAXIAS/Chapter 11"));
        assert!(resume_chapters(&local, &progress).is_empty());

        set_chapter_read(&mut progress, &chapter, "GALAXIAS", &local, false);
        assert!(!progress.is_read(&chapter_read_key(&chapter)));
        assert_eq!(resume_chapters(&local, &progress).len(), 1);
    }

    #[test]
    fn empty_homepage_cannot_replace_the_successful_discovery_cache() {
        let url = Url::parse(BASE).unwrap();
        assert!(parse_discovery_response("<html><body></body></html>", &url).is_err());

        let response = r#"<article data-tip="GALAXIAS"><a href="/series/01ABC/GALAXIAS">GALAXIAS</a></article>"#;
        let series = parse_discovery_response(response, &url).unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].title, "GALAXIAS");
    }

    #[test]
    fn dashboard_cards_align_to_the_top_and_scrollbars_do_not_float_over_content() {
        let ctx = egui::Context::default();
        style(&ctx);
        assert!(!ctx.style().spacing.scroll.floating);

        let mut card_rects = Vec::new();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(760.0, 500.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::ScrollArea::horizontal()
                            .id_salt("dashboard_layout_regression")
                            .show(ui, |ui| {
                                dashboard_card_row(ui, |ui| {
                                    for (title, subtitle, action) in [
                                        ("Galaxias", "Chapter 10", "Reprendre"),
                                        (
                                            "A manga title that is much longer than the card width",
                                            "Chapter 123 · Page 18 sur 42",
                                            "Voir les chapitres",
                                        ),
                                        ("Berserk", "0 % lu", "Commencer"),
                                    ] {
                                        card_rects
                                            .push(dashboard_card(ui, title, subtitle, action).rect);
                                    }
                                });
                            });
                    });
                });
            },
        );

        assert_eq!(card_rects.len(), 3);
        assert!(card_rects
            .iter()
            .all(|rect| rect.min.y == card_rects[0].min.y));
    }

    #[test]
    fn dashboard_carousel_aligns_with_cards_above() {
        let ctx = egui::Context::default();
        style(&ctx);
        let mut app = App::new();
        app.section = 0;
        app.discoveries[DiscoverySource::WeebCentral as usize].cache = Some(DiscoveryCache {
            fetched_at: SystemTime::now(),
            series: (0..8)
                .map(|i| Series {
                    title: format!("Series {i}"),
                    url: format!("https://weebcentral.com/series/{i}/S{i}"),
                    latest: String::new(),
                    provider: Provider::WeebCentral,
                    cover_url: None,
                    latest_id: String::new(),
                })
                .collect(),
        });
        let mut output = Default::default();
        for _ in 0..3 {
            output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1024.0, 655.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.dashboard(ctx);
                },
            );
        }
        let header_box = output
            .shapes
            .iter()
            .find_map(|cs| match &cs.shape {
                egui::epaint::Shape::Rect(r)
                    if r.rect.min.x > 0.0 && r.rect.width() > 900.0 && r.rect.height() > 80.0 =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .expect("missing dashboard header box");
        let carousel_clips: Vec<egui::Rect> = output
            .shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                egui::epaint::Shape::Rect(r)
                    if (r.rect.width() - 252.0).abs() < 2.0 && r.rect.height() > 80.0 =>
                {
                    Some(cs.clip_rect)
                }
                _ => None,
            })
            .collect();
        assert!(!carousel_clips.is_empty());
        for clip in carousel_clips {
            assert!(
                (clip.max.x - header_box.max.x).abs() < 0.01,
                "carousel clip right {} should align with header box right {}",
                clip.max.x,
                header_box.max.x
            );
        }
    }

    #[test]
    fn dashboard_carousel_scrolls_horizontally_with_mouse_wheel() {
        let ctx = egui::Context::default();
        style(&ctx);
        let mut app = App::new();
        app.section = 0;
        app.discoveries[DiscoverySource::WeebCentral as usize].cache = Some(DiscoveryCache {
            fetched_at: SystemTime::now(),
            series: (0..8)
                .map(|i| Series {
                    title: format!("Series {i}"),
                    url: format!("https://weebcentral.com/series/{i}/S{i}"),
                    latest: String::new(),
                    provider: Provider::WeebCentral,
                    cover_url: None,
                    latest_id: String::new(),
                })
                .collect(),
        });

        let mut render = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1024.0, 655.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| app.dashboard(ctx),
            )
        };

        let first_card_min_x = |output: &egui::FullOutput| {
            output
                .shapes
                .iter()
                .find_map(|cs| match &cs.shape {
                    egui::epaint::Shape::Rect(r)
                        if (r.rect.width() - 252.0).abs() < 2.0 && r.rect.height() > 80.0 =>
                    {
                        Some(r.rect.min.x)
                    }
                    _ => None,
                })
                .expect("missing carousel card")
        };

        let initial = render(Vec::new());
        let initial_x = first_card_min_x(&initial);

        let _ = render(vec![
            egui::Event::PointerMoved(egui::Pos2::new(120.0, 330.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -120.0),
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let after = render(Vec::new());
        let after_x = first_card_min_x(&after);
        assert!(
            after_x < initial_x - 20.0,
            "expected carousel to scroll horizontally (initial_x={initial_x}, after_x={after_x})"
        );
    }

    #[test]
    fn dashboard_carousel_scroll_is_faster_than_default() {
        let run_scroll = |boost: bool, delta: Vec2| {
            let ctx = egui::Context::default();
            style(&ctx);
            let mut offset_x = 0.0_f32;
            for step in 0..3 {
                let events = if step == 1 {
                    vec![
                        egui::Event::PointerMoved(egui::Pos2::new(200.0, 200.0)),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]
                } else {
                    Vec::new()
                };
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(800.0, 400.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            if boost {
                                let out = dashboard_carousel_scroll(ui, "carousel_boosted", |ui| {
                                    ui.allocate_space(Vec2::new(2000.0, 200.0));
                                });
                                offset_x = out.state.offset.x;
                            } else {
                                ui.scope(|ui| {
                                    ui.style_mut().always_scroll_the_only_direction = true;
                                    let out = egui::ScrollArea::horizontal()
                                        .id_salt("carousel_default")
                                        .show(ui, |ui| {
                                            ui.allocate_space(Vec2::new(2000.0, 200.0));
                                        });
                                    offset_x = out.state.offset.x;
                                });
                            }
                        });
                    },
                );
            }
            offset_x
        };

        for delta in [Vec2::new(0.0, -60.0), Vec2::new(-60.0, 0.0)] {
            let normal = run_scroll(false, delta);
            let boosted = run_scroll(true, delta);
            assert!(
                normal > 0.0,
                "expected normal carousel scroll to move for {delta:?}"
            );
            assert!(
                boosted >= normal * 1.75,
                "expected boosted carousel scroll ({boosted}) to be faster than normal ({normal}) for {delta:?}"
            );
        }
    }

    #[test]
    fn settings_scroll_is_faster_than_default() {
        let run_scroll = |boost: bool| {
            let ctx = egui::Context::default();
            style(&ctx);
            let mut offset_y = 0.0_f32;
            for step in 0..3 {
                let events = if step == 1 {
                    vec![
                        egui::Event::PointerMoved(egui::Pos2::new(200.0, 200.0)),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, -60.0),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]
                } else {
                    Vec::new()
                };
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(800.0, 400.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let out = egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    if boost {
                                        apply_settings_scroll_boost(ui);
                                    }
                                    ui.allocate_space(Vec2::new(200.0, 2000.0));
                                });
                            offset_y = out.state.offset.y;
                        });
                    },
                );
            }
            offset_y
        };

        let normal = run_scroll(false);
        let boosted = run_scroll(true);
        assert!(normal > 0.0, "expected normal scroll to move");
        assert!(
            boosted >= normal * 2.5,
            "expected boosted settings scroll ({boosted}) to be much faster than normal ({normal})"
        );
    }

    #[test]
    fn bell_pointer_click_opens_and_closes_notifications_at_minimum_width() {
        let ctx = egui::Context::default();
        let state_directory = tempfile::tempdir().unwrap();
        let mut app = App::new();
        app.notifications_state_path = state_directory.path().join("notifications-state.json");
        app.notifications_open = false;
        app.notifications_unread = true;
        app.new_chapters.push((
            Series {
                title: "GALAXIAS".into(),
                url: "https://weebcentral.com/series/01ABC/GALAXIAS".into(),
                latest: "Chapter 20".into(),
                provider: Provider::WeebCentral,
                cover_url: None,
                latest_id: "CH20".into(),
            },
            "10 nouveaux · Chapter 11–Chapter 20".into(),
        ));
        let state_path = app.notifications_state_path.clone();
        let mut render = |events| {
            let mut bell = egui::Rect::NOTHING;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(760.0, 500.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::TopBottomPanel::top("test_header").show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("RustyNeko");
                            app.navigation(ui);
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                bell = app.notification_button(ui);
                            });
                        });
                    });
                },
            );
            (bell, app.notifications_open)
        };
        let (bell, open) = render(Vec::new());
        assert!(!open);
        assert!(bell.min.x >= 0.0 && bell.max.x <= 760.0);
        let pos = bell.center();
        let click = |pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        render(vec![egui::Event::PointerMoved(pos), click(true)]);
        assert!(render(vec![click(false)]).1);
        assert!(!load_notifications_unread(&state_path, true));
        render(vec![click(true)]);
        assert!(!render(vec![click(false)]).1);
    }

    #[test]
    fn notification_file_survives_reload_and_can_be_replaced_after_dismissal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("new-chapters.json");
        let notices = vec![(
            Series {
                title: "GALAXIAS".into(),
                url: "https://weebcentral.com/series/01ABC/GALAXIAS".into(),
                latest: "Chapter 35".into(),
                provider: Provider::WeebCentral,
                cover_url: None,
                latest_id: "CH35".into(),
            },
            "Chapter 35".to_owned(),
        )];
        write_cache_json(&path, &notices).unwrap();
        let mut restored: Vec<(Series, String)> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(restored[0].0.url, notices[0].0.url);
        assert_eq!(restored[0].1, "Chapter 35");
        retain_followed_notifications(&mut restored, std::slice::from_ref(&notices[0].0));
        assert_eq!(restored.len(), 1);
        retain_followed_notifications(&mut restored, &[]);
        assert!(restored.is_empty());
        write_cache_json(&path, &restored).unwrap();
        let restored: Vec<(Series, String)> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(restored.is_empty());
    }

    #[test]
    fn series_notification_is_updated_or_removed_when_no_chapters_are_missing() {
        let series = Series {
            title: "GALAXIAS".into(),
            url: "https://weebcentral.com/series/01ABC/GALAXIAS".into(),
            latest: "Chapter 20".into(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: "CH20".into(),
        };
        let mut notices = vec![(series.clone(), "Chapter 11-Chapter 20".into())];

        assert!(!update_series_notification(
            &mut notices,
            &series,
            Some("Chapter 11-Chapter 20".into())
        ));
        assert_eq!(notices.len(), 1);
        assert!(update_series_notification(&mut notices, &series, None));
        assert!(notices.is_empty());
        assert!(update_series_notification(
            &mut notices,
            &series,
            Some("Chapter 21-Chapter 22".into())
        ));
        assert_eq!(notices[0].1, "Chapter 21-Chapter 22");
    }

    #[test]
    fn bell_reports_only_new_missing_chapters_for_both_marker_formats() {
        let chapter = |id: &str, downloaded| Chapter {
            publication_date: None,
            title: id.into(),
            url: format!("https://weebcentral.com/chapters/{id}"),
            downloaded,
            provider: Provider::WeebCentral,
            scanlation_group_id: None,
            scanlation_group_name: None,
        };
        let chapters = [
            chapter("4", true),
            chapter("3", false),
            chapter("2", false),
            chapter("1", false),
        ];
        for marker in ["2", "https://weebcentral.com/chapters/2"] {
            let notices = missing_new_chapters(&chapters, Provider::WeebCentral, marker);
            assert_eq!(
                notices
                    .iter()
                    .map(|chapter| chapter.title.as_str())
                    .collect::<Vec<_>>(),
                ["3"]
            );
        }
        assert!(missing_new_chapters(&chapters, Provider::WeebCentral, "4").is_empty());
        let uninitialized = [
            chapter("4", false),
            chapter("3", false),
            chapter("2", false),
            chapter("1", false),
        ];
        assert!(missing_new_chapters(&uninitialized, Provider::WeebCentral, "").is_empty());
    }

    #[test]
    fn first_favorite_scan_sets_a_baseline_without_a_false_notification() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new();
        app.bookmarks_path = directory.path().join("bookmarks.json");
        app.new_chapters.clear();
        app.notifications_unread = false;
        app.bookmarks = vec![Series {
            title: "GALAXIAS".into(),
            url: "https://weebcentral.com/series/01ABC/GALAXIAS".into(),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        }];
        let chapters = ["35", "34"].map(|id| Chapter {
            publication_date: None,
            title: format!("Chapter {id}"),
            url: format!("https://weebcentral.com/chapters/{id}"),
            downloaded: false,
            provider: Provider::WeebCentral,
            scanlation_group_id: None,
            scanlation_group_name: None,
        });

        app.record_new_chapters(&app.bookmarks[0].url.clone(), &chapters);

        assert_eq!(app.bookmarks[0].latest_id, "35");
        assert!(app.new_chapters.is_empty());
        assert!(!app.notifications_unread);
        let saved: Vec<Series> =
            serde_json::from_slice(&std::fs::read(&app.bookmarks_path).unwrap()).unwrap();
        assert_eq!(saved[0].latest_id, "35");
    }

    #[test]
    fn auto_download_queues_only_new_missing_chapters_once_when_enabled() {
        assert!(!Preferences::default().auto_download);
        assert!(
            !serde_json::from_str::<Preferences>("{}")
                .unwrap()
                .auto_download
        );
        let mut app = App::new();
        let directory = tempfile::tempdir().unwrap();
        app.bookmarks_path = directory.path().join("bookmarks.json");
        app.notifications_path = directory.path().join("new-chapters.json");
        app.pending_notifications_path = directory.path().join("pending-chapters.json");
        app.chapter_history.clear();
        app.new_chapters.clear();
        let (jobs, queued) = mpsc::channel();
        app.download_jobs = jobs;
        app.queue.clear();
        let series = Series {
            title: "Test series".into(),
            url: "https://weebcentral.com/series/01ABC".into(),
            latest: "Chapter 1".into(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: "1".into(),
        };
        let chapters =
            [("5", false), ("4", true), ("3", false), ("1", true)].map(|(id, downloaded)| {
                Chapter {
                    publication_date: None,
                    title: format!("Chapter {id}"),
                    url: format!("https://weebcentral.com/chapters/{id}"),
                    downloaded,
                    provider: Provider::WeebCentral,
                    scanlation_group_id: None,
                    scanlation_group_name: None,
                }
            });
        app.bookmarks = vec![series.clone()];
        app.new_chapters = vec![(series.clone(), "Chapter 3-Chapter 5".into())];
        app.notifications_unread = true;
        app.auto_download = false;
        app.record_new_chapters(&series.url, &chapters);
        assert!(queued.try_recv().is_err());
        app.auto_download = true;
        app.record_new_chapters(&series.url, &chapters);
        app.record_new_chapters(&series.url, &chapters);
        assert_eq!(
            queued
                .try_iter()
                .map(|job| match job {
                    Job::Download { chapter_title, .. } => chapter_title,
                    _ => panic!("expected a download job"),
                })
                .collect::<Vec<_>>(),
            ["Chapter 3", "Chapter 5"]
        );
    }

    #[test]
    fn downloaded_chapters_stay_in_history_but_leave_pending_notifications() {
        let mut app = App::new();
        let directory = tempfile::tempdir().unwrap();
        app.bookmarks_path = directory.path().join("bookmarks.json");
        app.notifications_path = directory.path().join("new-chapters.json");
        app.pending_notifications_path = directory.path().join("pending-chapters.json");
        app.chapter_history.clear();
        app.new_chapters.clear();
        let series = Series {
            title: "Test series".into(),
            url: "https://weebcentral.com/series/01ABC".into(),
            latest: "Chapter 1".into(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: "1".into(),
        };
        let chapter = |id: &str, downloaded| Chapter {
            publication_date: None,
            title: format!("Chapter {id}"),
            url: format!("https://weebcentral.com/chapters/{id}"),
            downloaded,
            provider: Provider::WeebCentral,
            scanlation_group_id: None,
            scanlation_group_name: None,
        };
        let chapters = [chapter("3", false), chapter("2", false), chapter("1", true)];
        app.bookmarks = vec![series.clone()];

        app.record_new_chapters(&series.url, &chapters);
        assert_eq!(app.new_chapters.len(), 1);
        assert_eq!(
            app.chapter_history
                .iter()
                .map(|(_, chapter)| chapter.as_str())
                .collect::<Vec<_>>(),
            ["Chapter 2", "Chapter 3"]
        );
        let saved: Vec<(Series, String)> =
            serde_json::from_slice(&std::fs::read(&app.notifications_path).unwrap()).unwrap();
        assert_eq!(
            saved
                .iter()
                .map(|(_, chapter)| chapter.as_str())
                .collect::<Vec<_>>(),
            ["Chapter 2", "Chapter 3"]
        );

        // Simulate the end of the download: the chapter is now local and the
        // pending entry is cleared, but the history file keeps the releases.
        let downloaded = [chapter("3", true), chapter("2", true), chapter("1", true)];
        app.record_new_chapters(&series.url, &downloaded);
        assert!(app.new_chapters.is_empty());
        assert_eq!(app.chapter_history.len(), 2);
        let saved: Vec<(Series, String)> =
            serde_json::from_slice(&std::fs::read(&app.notifications_path).unwrap()).unwrap();
        assert_eq!(
            saved
                .iter()
                .map(|(_, chapter)| chapter.as_str())
                .collect::<Vec<_>>(),
            ["Chapter 2", "Chapter 3"]
        );
    }

    #[test]
    fn resuming_auto_download_queues_cached_updates_and_refreshes_uncached_notices() {
        let mut app = App::new();
        let (download_jobs, downloads) = mpsc::channel();
        let (scan_jobs, scans) = mpsc::channel();
        app.download_jobs = download_jobs;
        app.scan_jobs = scan_jobs;
        app.auto_download = true;
        let series = |name: &str| Series {
            title: name.into(),
            url: format!("https://weebcentral.com/series/{name}"),
            latest: "Chapter 1".into(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: "1".into(),
        };
        let cached = series("Cached");
        let uncached = series("Uncached");
        let unrelated = series("Unrelated");
        app.bookmarks = vec![cached.clone(), uncached.clone(), unrelated];
        app.new_chapters = vec![
            (cached.clone(), "Chapter 2".into()),
            (uncached.clone(), "Chapter 2".into()),
        ];
        let chapters = [("2", false), ("1", true)]
            .map(|(id, downloaded)| Chapter {
                publication_date: None,
                title: format!("Chapter {id}"),
                url: format!("https://weebcentral.com/chapters/{id}"),
                downloaded,
                provider: Provider::WeebCentral,
                scanlation_group_id: None,
                scanlation_group_name: None,
            })
            .to_vec();
        app.chapter_cache.clear();
        app.chapter_cache.insert(
            cached.url.clone(),
            CachedChapters {
                loaded_at: Instant::now(),
                chapters,
            },
        );

        app.resume_detected_downloads();
        app.resume_detected_downloads();
        assert!(matches!(
            downloads.try_recv(),
            Ok(Job::Download { series_url, chapter_title, .. })
                if series_url == cached.url && chapter_title == "Chapter 2"
        ));
        assert!(downloads.try_recv().is_err());
        assert!(matches!(
            scans.try_recv(),
            Ok(Job::Check { series_url, .. }) if series_url == uncached.url
        ));
        assert!(scans.try_recv().is_err());
        assert_eq!(app.scan_pending, 1);
    }

    #[test]
    fn resume_selects_one_lowest_unfinished_chapter_per_series() {
        let local = |series: &str, chapter: &str| {
            (
                format!("{series}/{chapter}"),
                series.to_owned(),
                chapter.to_owned(),
                PathBuf::new(),
                10,
            )
        };
        let chapters = [
            local("GALAXIAS", "Chapter 10"),
            local("GALAXIAS", "Chapter 2"),
            local("GALAXIAS", "Chapter 1.5"),
            local("GALAXIAS", "Chapter 1"),
            local("After God", "Chapter 4"),
        ];
        let mut progress = ProgressStore::default();
        progress.update(
            chapters[3].0.clone(),
            crate::reader::ChapterProgress {
                page: 9,
                total_pages: 10,
            },
        );
        progress.update(
            chapters[2].0.clone(),
            crate::reader::ChapterProgress {
                page: 3,
                total_pages: 10,
            },
        );
        let result = resume_chapters(&chapters, &progress);
        assert_eq!(result.len(), 2);
        assert_eq!(result[1].2, "Chapter 1.5");
    }

    #[tokio::test]
    #[ignore = "queries the live WeebCentral and MangaDex catalogs"]
    async fn discovery_refresh_reads_both_catalogs_and_persists_results() {
        let client = Client::builder()
            .user_agent("Mozilla/5.0 RustyNeko/0.1")
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = NotifySender { tx, ctx: None };
        for source in [DiscoverySource::WeebCentral, DiscoverySource::MangaDex] {
            run_job(
                &client,
                Job::Discover(source),
                &tx,
                1200,
                500,
                true,
                root.path().into(),
                "en",
            )
            .await
            .unwrap();
            let Message::Discovery(returned_source, Ok(series)) = rx.try_recv().unwrap() else {
                panic!("expected discoveries");
            };
            assert_eq!(returned_source, source);
            assert!(!series.is_empty());
            if source == DiscoverySource::MangaDex {
                assert!(series.len() <= DISCOVERY_CARD_LIMIT);
            }
            let path = root.path().join(source.cache_path().file_name().unwrap());
            let mut row = DiscoveryRow::default();
            row.finish(Ok(series), &path);
            let restored = DiscoveryRow::load(&path).cache.unwrap();
            assert!(restored.fetched_at.elapsed().unwrap() < Duration::from_secs(30));
            assert!(restored.series.iter().all(|series| {
                Provider::from_series_url(&series.url) == Some(source.provider())
            }));
            println!(
                "{}: {} manga titles cached",
                source.provider().label(),
                restored.series.len()
            );
            run_job(
                &client,
                search_job(0, source.provider(), "Berserk").unwrap(),
                &tx,
                1200,
                500,
                true,
                root.path().into(),
                "en",
            )
            .await
            .unwrap();
            let Message::Search(0, Ok(matches)) = rx.try_recv().unwrap() else {
                panic!("expected desktop search results");
            };
            assert!(matches.iter().any(|series| {
                series.provider == source.provider() && series.title.eq_ignore_ascii_case("Berserk")
            }));
        }
    }

    #[test]
    fn switching_series_restores_cached_chapters_without_a_second_request() {
        let mut app = App::new();
        let (jobs, requests) = mpsc::channel();
        let (responses, rx) = mpsc::channel();
        app.jobs = jobs;
        app.rx = rx;
        let series = |name: &str| Series {
            title: name.into(),
            url: name.into(),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        };
        let a = series("A");
        let b = series("B");
        app.select_series(a.clone());
        app.select_series(b);
        let output_directory = app.output_dir.lock().unwrap().clone();
        responses
            .send(Message::Chapters {
                series_url: a.url.clone(),
                output_directory,
                scan: false,
                chapters: vec![Chapter {
                    publication_date: None,
                    title: "Chapter 1".into(),
                    url: "chapter-1".into(),
                    downloaded: false,
                    provider: Provider::WeebCentral,
                    scanlation_group_id: None,
                    scanlation_group_name: None,
                }],
            })
            .unwrap();
        app.poll();
        assert!(
            app.chapters.is_empty(),
            "late response replaced the selected series"
        );
        app.select_series(a.clone());
        assert_eq!(app.chapters[0].title, "Chapter 1");
        assert_eq!(requests.try_iter().count(), 2);
        app.chapter_cache.get_mut(&a.url).unwrap().loaded_at -= CHAPTER_CACHE_TTL;
        app.select_series(a);
        assert_eq!(
            app.chapters[0].title, "Chapter 1",
            "refresh blanked cached chapters"
        );
        assert!(matches!(requests.try_recv(), Ok(Job::Chapters { .. })));
    }

    #[test]
    fn rapid_reselection_does_not_duplicate_a_pending_chapter_request() {
        let mut app = App::new();
        let (jobs, requests) = mpsc::channel();
        let (responses, rx) = mpsc::channel();
        app.jobs = jobs;
        app.rx = rx;
        let series = |name: &str| Series {
            title: name.into(),
            url: format!("https://weebcentral.com/series/{name}"),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        };
        let a = series("A");
        let b = series("B");

        app.select_series(a.clone());
        app.select_series(b.clone());
        app.select_series(a.clone());
        assert_eq!(requests.try_iter().count(), 2);
        assert!(app.chapter_requests_in_flight.contains(&a.url));

        responses
            .send(Message::Error(
                Some(a.url.clone()),
                "temporary failure".into(),
            ))
            .unwrap();
        app.poll();
        assert!(!app.chapter_requests_in_flight.contains(&a.url));

        app.select_series(a);
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[test]
    fn favorite_scan_skips_a_series_with_a_manual_chapter_request_in_flight() {
        let mut app = App::new();
        let (jobs, requests) = mpsc::channel();
        app.scan_jobs = jobs;
        let series = |name: &str| Series {
            title: name.into(),
            url: format!("https://weebcentral.com/series/{name}"),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        };
        let loading = series("loading");
        let idle = series("idle");
        app.bookmarks = vec![loading.clone(), idle.clone()];
        app.chapter_requests_in_flight.insert(loading.url.clone());

        app.check_favorites();

        assert_eq!(app.scan_pending, 1);
        assert!(app.chapter_requests_in_flight.contains(&idle.url));
        assert!(matches!(
            requests.try_recv(),
            Ok(Job::Check { series_url, .. }) if series_url == idle.url
        ));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn completed_queue_entry_only_reconciles_the_correct_local_chapter() {
        let library = tempfile::tempdir().unwrap();
        let other_library = tempfile::tempdir().unwrap();
        let chapter_url = "https://weebcentral.com/chapters/example";
        let archive = library.path().join("Chapter 1.cbz");
        let entry = DownloadEntry {
            url: chapter_url.into(),
            title: "Chapter 1".into(),
            pages: None,
            job: None,
            state: DownloadState::Complete(archive.clone()),
        };
        std::fs::write(&archive, b"published output").unwrap();
        assert!(entry.completed_in(chapter_url, library.path()));
        assert!(!entry.completed_in(chapter_url, other_library.path()));
        assert!(!entry.completed_in("another chapter", library.path()));
        std::fs::remove_file(archive).unwrap();
        assert!(!entry.completed_in(chapter_url, library.path()));
    }

    #[test]
    fn saves_and_reloads_custom_unc_and_local_download_directories() {
        let dir = tempfile::tempdir().unwrap();
        let prefs_file = dir.path().join("nested/preferences.json");
        let previous_default = PathBuf::from(r"C:\Users\Example\Downloads\RustyNeko");
        let fallback_default = PathBuf::from(r"C:\Users\Example\Downloads\RustyNeko\mangas");

        for custom in [
            r"\\NasNas\docker\kavita\mangas",
            r#"  "\\NasNas\docker\kavita\mangas"  "#,
            dir.path().to_str().unwrap(),
        ] {
            let prefs = Preferences {
                download_directory: custom.to_owned(),
                export_cbz: false,
                ..Preferences::default()
            };
            save_preferences_to(&prefs_file, &prefs).unwrap();
            let reloaded = load_preferences_from(&prefs_file);
            let resolved = resolve_download_directory_with_defaults(
                &reloaded,
                &previous_default,
                &fallback_default,
            );
            let expected = normalize_directory_input(custom).unwrap();
            assert_eq!(resolved, expected);
            assert!(!reloaded.export_cbz);
        }

        // Empty or legacy default falls back to the current default; custom paths do not.
        let empty = Preferences::default();
        assert_eq!(
            resolve_download_directory_with_defaults(&empty, &previous_default, &fallback_default),
            fallback_default
        );
        let legacy = Preferences {
            download_directory: previous_default.display().to_string(),
            ..Preferences::default()
        };
        assert_eq!(
            resolve_download_directory_with_defaults(&legacy, &previous_default, &fallback_default),
            fallback_default
        );
    }

    #[test]
    fn apply_download_directory_persists_preferences_detects_chapters_and_reports_write_errors() {
        use std::io::Write as _;
        use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

        let config_dir = tempfile::tempdir().unwrap();
        let library_dir = tempfile::tempdir().unwrap();
        let series_dir = library_dir.path().join("After God");
        std::fs::create_dir_all(&series_dir).unwrap();
        std::fs::write(series_dir.join("cover.jpg"), b"cover image").unwrap();
        std::fs::write(series_dir.join("series.json"), b"{}").unwrap();
        for (name, title) in [
            ("Chapter 1.cbz", "Chapter 1"),
            (
                "Chapter 57 Friends Forever.cbz",
                "Chapter 57: Friends Forever",
            ),
        ] {
            let file = std::fs::File::create(series_dir.join(name)).unwrap();
            let mut archive = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            archive.start_file("001.jpg", options).unwrap();
            archive.write_all(b"page").unwrap();
            archive.start_file("ComicInfo.xml", options).unwrap();
            archive
                .write_all(format!("<ComicInfo><Title>{title}</Title></ComicInfo>").as_bytes())
                .unwrap();
            archive.finish().unwrap();
        }

        let mut app = App::new();
        app.preferences_path = config_dir.path().join("preferences.json");
        app.selected = Some(Series {
            title: "After God".into(),
            url: "https://weebcentral.com/series/01TEST/After-God".into(),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        });
        app.chapters = vec![
            Chapter {
                publication_date: None,
                title: "Chapter 1".into(),
                url: "https://weebcentral.com/chapters/1".into(),
                downloaded: false,
                provider: Provider::WeebCentral,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
            Chapter {
                publication_date: None,
                title: "Chapter 57".into(),
                url: "https://weebcentral.com/chapters/57".into(),
                downloaded: false,
                provider: Provider::WeebCentral,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
            Chapter {
                publication_date: None,
                title: "Chapter 99".into(),
                url: "https://weebcentral.com/chapters/99".into(),
                downloaded: false,
                provider: Provider::WeebCentral,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
        ];

        let quoted = format!("\"{}\"", library_dir.path().display());
        assert!(app.apply_download_directory(PathBuf::from(quoted)).unwrap());
        assert_eq!(*app.output_dir.lock().unwrap(), library_dir.path());
        assert_eq!(
            app.download_directory,
            library_dir.path().display().to_string()
        );
        assert!(app.chapters[0].downloaded);
        assert!(app.chapters[1].downloaded);
        assert!(!app.chapters[2].downloaded);

        let saved = load_preferences_from(&app.preferences_path);
        assert_eq!(
            PathBuf::from(&saved.download_directory),
            library_dir.path().to_path_buf()
        );

        let local = collect_local_chapters(library_dir.path());
        assert_eq!(local.len(), 2);
        assert!(local.iter().all(|(_, series, ..)| series == "After God"));

        // Write error when preferences_path parent is an existing file must fail visibly.
        let blocking_file = config_dir.path().join("not-a-directory");
        std::fs::write(&blocking_file, b"occupied").unwrap();
        app.preferences_path = blocking_file.join("preferences.json");
        let other_dir = tempfile::tempdir().unwrap();
        let err = app
            .apply_download_directory(other_dir.path().to_path_buf())
            .unwrap_err();
        assert!(err.starts_with("Impossible d’enregistrer les préférences"));
        assert_eq!(*app.output_dir.lock().unwrap(), library_dir.path());
    }

    #[test]
    fn export_cbz_and_request_delays_persist_without_enregistrer() {
        let config_dir = tempfile::tempdir().unwrap();
        let library_dir = tempfile::tempdir().unwrap();
        let mut app = App::new();
        app.preferences_path = config_dir.path().join("preferences.json");
        app.download_directory = library_dir.path().display().to_string();
        *app.output_dir.lock().unwrap() = library_dir.path().to_path_buf();
        app.needs_setup = false;
        app.setup_completed = true;
        app.export_cbz = true;
        app.cbz.store(true, Ordering::Relaxed);
        app.request_delays = ConnectorDelays::default();
        *app.delay.lock().unwrap() = app.request_delays;

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(720.0, 480.0));
        let run_settings_frame = |app: &mut App, events: Vec<egui::Event>| {
            let mut out = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        out = Some(app.download_settings_ui(ui));
                    });
                },
            );
            out.unwrap()
        };

        // Initial layout without rendering or scrolling to "Enregistrer".
        let frame_rects = run_settings_frame(&mut app, Vec::new());
        let cbz_center = frame_rects.cbz_rect.center();
        let slider_rect = frame_rects.first_delay_slider_rect;
        assert!(!app.preferences_path.exists());

        // 1. Clicking the CBZ checkbox syncs self.cbz and persists preferences.json immediately.
        run_settings_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(cbz_center),
                egui::Event::PointerButton {
                    pos: cbz_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run_settings_frame(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: cbz_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert!(!app.export_cbz);
        assert!(!app.cbz.load(Ordering::Relaxed));
        let saved = load_preferences_from(&app.preferences_path);
        assert!(!saved.export_cbz);
        assert_eq!(app.status, "Préférences enregistrées");

        // 2. Dragging and releasing a request-delay slider syncs self.delay and persists on release.
        let drag_start = egui::pos2(slider_rect.left() + 12.0, slider_rect.center().y);
        let drag_end = egui::pos2(slider_rect.left() + 72.0, slider_rect.center().y);
        run_settings_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(drag_start),
                egui::Event::PointerButton {
                    pos: drag_start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run_settings_frame(&mut app, vec![egui::Event::PointerMoved(drag_end)]);
        run_settings_frame(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: drag_end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_ne!(
            app.request_delays.weebcentral_ms,
            ConnectorDelays::default().weebcentral_ms
        );
        assert_eq!(*app.delay.lock().unwrap(), app.request_delays);
        let saved = load_preferences_from(&app.preferences_path);
        assert_eq!(saved.connector_delays, Some(app.request_delays));
        assert_eq!(
            saved.request_delay_ms,
            Some(app.request_delays.weebcentral_ms)
        );

        // 3. Leaving section 4 (sync_pending_settings) and on_exit also flush pending edits.
        app.export_cbz = true;
        app.request_delays.mangadex_ms = 3200;
        app.sync_pending_settings();
        assert!(app.cbz.load(Ordering::Relaxed));
        assert_eq!(app.delay.lock().unwrap().mangadex_ms, 3200);
        let saved = load_preferences_from(&app.preferences_path);
        assert!(saved.export_cbz);
        assert_eq!(saved.connector_delays.unwrap().mangadex_ms, 3200);

        app.request_delays.mangadot_ms = 2_400;
        eframe::App::on_exit(&mut app, None);
        assert_eq!(app.delay.lock().unwrap().mangadot_ms, 2_400);
        let saved = load_preferences_from(&app.preferences_path);
        assert_eq!(saved.connector_delays.unwrap().mangadot_ms, 2_400);

        // 4. Write errors report visibly and leave cbz/delay unsynced so retries still trigger.
        let blocking_file = config_dir.path().join("blocked");
        std::fs::write(&blocking_file, b"occupied").unwrap();
        app.preferences_path = blocking_file.join("preferences.json");
        app.export_cbz = false;
        app.sync_pending_settings();
        assert!(app
            .status
            .starts_with("Impossible d’enregistrer les préférences"));
        assert!(app.cbz.load(Ordering::Relaxed));
    }

    #[tokio::test]
    #[ignore = "downloads one live WeebCentral chapter into a temporary library"]
    async fn desktop_download_reports_each_page_and_only_publishes_the_cbz() {
        use crate::archive::chapter_archive_path;

        let library = tempfile::tempdir().unwrap();
        let folder = library.path().join("GALAXIAS/Chapter 35");
        let archive = chapter_archive_path(&folder);
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = NotifySender { tx, ctx: None };
        let url = "https://weebcentral.com/chapters/01M5DQ7JPV4Y2YCHJR5A9XHJA3";
        let download = run_job(
            &client,
            Job::Download {
                provider: Provider::WeebCentral,
                url: url.into(),
                series_url: "https://weebcentral.com/series/01J76XY9".into(),
                series_title: "GALAXIAS".into(),
                chapter_title: "Chapter 35".into(),
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
            &tx,
            900,
            500,
            true,
            library.path().to_owned(),
            "en",
        );
        let mut download = std::pin::pin!(download);
        loop {
            tokio::select! {
                result = &mut download => { result.unwrap(); break; }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    assert!(!folder.exists(), "image folder appeared in the library");
                }
            }
        }

        let mut progress = Vec::new();
        let mut saved = None;
        for event in rx.try_iter() {
            match event {
                Message::DownloadProgress(chapter, completed, total) => {
                    assert_eq!(chapter, url);
                    progress.push((completed, total));
                }
                Message::Downloaded { path, chapter_url } => {
                    assert_eq!(chapter_url, url);
                    saved = Some(PathBuf::from(path));
                }
                _ => panic!("unexpected download event"),
            }
        }
        let total = progress.first().expect("initial progress").1;
        assert!(total > 0);
        assert_eq!(
            progress,
            (0..=total).map(|page| (page, total)).collect::<Vec<_>>()
        );
        assert_eq!(saved.as_deref(), Some(archive.as_path()));
        assert_eq!(
            std::fs::read_dir(archive.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        let mut reader = ReaderState::open("galaxias-35", &archive).unwrap();
        assert_eq!(reader.page_count(), total);
        let (_, bytes) = reader.archive_page().unwrap().unwrap();
        image::load_from_memory(&bytes).unwrap();
        println!("Verified {total} page progress events, one CBZ and a decodable reader page");
    }

    #[tokio::test]
    #[ignore = "requires provided local Galaxias CBZ files and live WeebCentral access"]
    async fn galaxias_live_chapters_match_existing_cbz_library() {
        let output = default_download_directory();
        assert!(
            output.join("GALAXIAS/Chapter 35.cbz").is_file(),
            "provided Galaxias library is required for this local regression check"
        );
        let client = Client::builder()
            .user_agent("Mozilla/5.0 RustyNeko/0.1")
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = NotifySender { tx, ctx: None };
        run_job(
            &client,
            Job::Chapters {
                provider: Provider::WeebCentral,
                series_url: "https://weebcentral.com/series/01J76XYHG2EQ1BDMECZRFSKAY6/GALAXIAS"
                    .into(),
                series_title: "GALAXIAS".into(),
            },
            &tx,
            1200,
            500,
            true,
            output,
            "en",
        )
        .await
        .unwrap();
        match rx.recv().unwrap() {
            Message::Chapters { chapters, .. } => {
                assert!(chapters.len() >= 35);
                for number in 1..=35 {
                    let title = format!("Chapter {number}");
                    let chapter = chapters
                        .iter()
                        .find(|chapter| chapter.title == title)
                        .expect("chapter in WeebCentral list");
                    assert!(
                        chapter.downloaded,
                        "{title} must be recognized as downloaded"
                    );
                }
            }
            _ => panic!("expected chapter list"),
        }
    }

    #[test]
    fn resolve_series_output_directory_uses_override_when_present() {
        let base = PathBuf::from("C:/Mangas");
        let mut overrides = HashMap::new();
        overrides.insert(
            "https://weebcentral.com/series/abc".to_string(),
            "D:/CustomMangas".to_string(),
        );
        assert_eq!(
            resolve_series_output_directory(
                &base,
                &overrides,
                Some("https://weebcentral.com/series/abc")
            ),
            PathBuf::from("D:/CustomMangas")
        );
        assert_eq!(
            resolve_series_output_directory(
                &base,
                &overrides,
                Some("https://weebcentral.com/series/other")
            ),
            base
        );
    }

    #[test]
    fn per_series_folder_scroll_reset_and_preferences_import_work() {
        let home = tempfile::tempdir().unwrap();
        let mut app = App::new();
        app.preferences_path = home.path().join("preferences.json");
        app.bookmarks_path = home.path().join("bookmarks.json");
        let manga_a = Series {
            provider: Provider::WeebCentral,
            title: "GALAXIAS".into(),
            url: "https://weebcentral.com/series/galaxias".into(),
            cover_url: None,
            latest: String::new(),
            latest_id: String::new(),
        };
        let manga_b = Series {
            provider: Provider::WeebCentral,
            title: "Kagurabachi".into(),
            url: "https://weebcentral.com/series/kagurabachi".into(),
            cover_url: None,
            latest: String::new(),
            latest_id: String::new(),
        };

        app.select_series(manga_a.clone());
        assert!(app.reset_chapter_scroll);
        app.reset_chapter_scroll = false;
        app.select_series(manga_a.clone());
        assert!(!app.reset_chapter_scroll);
        app.select_series(manga_b.clone());
        assert!(app.reset_chapter_scroll);

        let custom_root = home.path().join("OtherLibrary");
        let picked_series_dir = custom_root.join("GALAXIAS");
        app.set_series_directory(&manga_a, picked_series_dir)
            .unwrap();
        assert_eq!(app.effective_output_directory(&manga_a.url), custom_root);

        let import_path = home.path().join("rules.json");
        let extra_dir = home.path().join("ExtraLibrary");
        let rules = Preferences {
            request_delay_ms: Some(450),
            export_cbz: false,
            download_directory: String::new(),
            connector_delays: None,
            bookmarks_file: String::new(),
            series_directories: HashMap::from([(
                manga_b.url.clone(),
                extra_dir.display().to_string(),
            )]),
            ..Preferences::default()
        };
        save_preferences_to(&import_path, &rules).unwrap();
        app.import_preferences_file(&import_path).unwrap();
        assert!(!app.export_cbz);
        assert_eq!(app.request_delays.weebcentral_ms, 450);
        assert_eq!(app.effective_output_directory(&manga_b.url), extra_dir);
    }

    #[test]
    fn existing_series_cover_prevents_refresh_and_webp_copy() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("After God!");
        std::fs::create_dir(&directory).unwrap();
        let cached_cover = root.path().join("cached.webp");
        std::fs::write(&cached_cover, b"cached image").unwrap();
        let series = Series {
            title: "After God".into(),
            url: "https://weebcentral.com/series/01TEST/After-God".into(),
            latest: String::new(),
            provider: Provider::WeebCentral,
            cover_url: None,
            latest_id: String::new(),
        };
        assert_eq!(series_cover_directory(root.path(), &series), directory);

        let mut app = App::new();
        let (jobs, requests) = mpsc::channel();
        app.scan_jobs = jobs;
        app.bookmarks = vec![series];
        *app.output_dir.lock().unwrap() = root.path().to_path_buf();
        app.series_directories.lock().unwrap().clear();
        let ctx = egui::Context::default();
        let count_missing_covers = |app: &mut App| {
            app.missing_covers_cache = None;
            assert_eq!(app.cached_missing_covers_count(&ctx), None);
            app.missing_covers_scan
                .take()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
        };
        let webp = directory.join("cover.webp");
        for name in ["cover", "cover.jpg", "COVER.PNG", "cover.webp"] {
            let existing = directory.join(name);
            std::fs::write(&existing, b"original image").unwrap();
            assert_eq!(count_missing_covers(&mut app), 0, "{name}");
            app.refresh_missing_covers();
            assert!(requests.try_recv().is_err(), "{name}");
            copy_cover_to_series_folder(&cached_cover, &directory).unwrap();
            assert_eq!(std::fs::read(&existing).unwrap(), b"original image");
            std::fs::remove_file(existing).unwrap();
            assert!(!webp.exists(), "{name}");
        }

        std::fs::write(directory.join("cover.json"), b"{}").unwrap();
        assert_eq!(count_missing_covers(&mut app), 1);
        app.refresh_missing_covers();
        assert!(matches!(requests.try_recv(), Ok(Job::RefreshCovers { .. })));
        copy_cover_to_series_folder(&cached_cover, &directory).unwrap();
        assert_eq!(std::fs::read(webp).unwrap(), b"cached image");
    }

    #[test]
    fn encode_cover_webp_converts_png_and_local_cover_path_uses_cover_dir() {
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(600, 900, image::Rgba([20, 40, 80, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        let webp = encode_cover_webp(&png_bytes).unwrap();
        assert!(webp.starts_with(b"RIFF"));
        assert_eq!(&webp[8..12], b"WEBP");

        let series = Series {
            provider: Provider::WeebCentral,
            title: "One Piece: Red".into(),
            url: "https://weebcentral.com/series/01/One-Piece".into(),
            cover_url: None,
            latest: String::new(),
            latest_id: String::new(),
        };
        let path = local_cover_path(&series);
        assert_eq!(
            path.parent().and_then(|p| p.file_name()),
            Some(std::ffi::OsStr::new("cover"))
        );
        assert_eq!(path.extension(), Some(std::ffi::OsStr::new("webp")));

        let anilist_json = br#"{
            "data": {
                "Page": {
                    "media": [
                        {
                            "title": { "romaji": "Other Manga", "english": null, "native": null },
                            "coverImage": { "extraLarge": "https://s4.anilist.co/other.jpg", "large": null }
                        },
                        {
                            "title": { "romaji": "One Piece", "english": "One Piece: Red", "native": null },
                            "coverImage": { "extraLarge": null, "large": "https://s4.anilist.co/op-red.jpg" }
                        }
                    ]
                }
            }
        }"#;
        assert_eq!(
            parse_anilist_cover_url(anilist_json, "One Piece: Red").unwrap(),
            Some("https://s4.anilist.co/op-red.jpg".to_string())
        );
    }

    #[test]
    fn file_logging_defaults_to_disabled() {
        assert!(!Preferences::default().log_enabled);
        let parsed: Preferences = serde_json::from_str("{}").unwrap();
        assert!(!parsed.log_enabled);
    }

    #[test]
    fn chapter_filter_supports_ranges_wildcards_and_groups() {
        let mk = |title: &str, group: Option<&str>| Chapter {
            provider: Provider::MangaDex,
            title: title.to_owned(),
            url: format!("https://mangadex.org/chapter/{title}"),
            downloaded: false,
            publication_date: None,
            scanlation_group_id: None,
            scanlation_group_name: group.map(str::to_owned),
        };
        let ch5 = mk("Chapter 5", Some("Alpha"));
        let ch12 = mk("Chapter 12.5 - Bonus", Some("BetaScans"));
        let ch30 = mk("Chapter 30", None);

        assert!(chapter_matches_filter(&ch12, "10-25"));
        assert!(!chapter_matches_filter(&ch5, "10-25"));
        assert!(!chapter_matches_filter(&ch30, "10..25"));
        assert!(chapter_matches_filter(&ch12, "*bonus*"));
        assert!(chapter_matches_filter(&ch12, "betascans"));
        assert!(!chapter_matches_filter(&ch5, "betascans"));
    }

    #[test]
    fn first_run_setup_detection_and_completion_work_without_precreating_folders() {
        let root = tempfile::tempdir().unwrap();
        let prefs_path = root.path().join("preferences.json");
        let default_prefs = Preferences::default();
        assert!(needs_first_run_setup(&prefs_path, &default_prefs));

        let legacy_prefs = Preferences {
            download_directory: root.path().join("ExistingMangas").display().to_string(),
            ..Preferences::default()
        };
        assert!(!needs_first_run_setup(&prefs_path, &legacy_prefs));

        let mut app = App::new();
        let chosen = root.path().join("MyChosenMangaDir");
        assert!(!chosen.exists());
        app.preferences_path = prefs_path.clone();
        app.download_directory = chosen.display().to_string();
        app.needs_setup = true;
        app.setup_completed = false;
        app.complete_setup().unwrap();

        assert!(chosen.is_dir());
        assert!(!app.needs_setup);
        assert!(app.setup_completed);
        let reloaded = load_preferences_from(&prefs_path);
        assert!(reloaded.setup_completed);
        assert!(!needs_first_run_setup(&prefs_path, &reloaded));
    }

    #[test]
    fn checking_button_keeps_label_and_counter_positions_fixed() {
        for right_to_left in [false, true] {
            let ctx = egui::Context::default();
            style(&ctx);
            let mut app = App::new();
            let label = text("Vérification", "Checking");
            app.scan_total = 25;

            let mut label_xs = Vec::new();
            let mut dots_xs = Vec::new();
            let mut suffix_xs = Vec::new();
            let mut seen_dots = Vec::new();

            for (step, (time, pending)) in [(0.0, 25), (0.25, 24), (0.5, 15), (0.75, 1)]
                .into_iter()
                .enumerate()
            {
                app.scan_pending = pending;
                let output = ctx.run(
                    egui::RawInput {
                        time: Some(time),
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(600.0, 120.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let layout = if right_to_left {
                                egui::Layout::right_to_left(Align::Center)
                            } else {
                                egui::Layout::left_to_right(Align::Center)
                            };
                            ui.with_layout(layout, |ui| {
                                app.check_favorites_button(ui, "Check");
                            });
                        });
                    },
                );

                let texts: Vec<(f32, String)> = output
                    .shapes
                    .iter()
                    .filter_map(|cs| match &cs.shape {
                        egui::epaint::Shape::Text(t) => {
                            Some((t.pos.x, t.galley.text().to_string()))
                        }
                        _ => None,
                    })
                    .collect();

                let label_pos = texts
                    .iter()
                    .find(|(_, s)| s == label)
                    .unwrap_or_else(|| panic!("step {step}: missing checking label in {texts:?}"))
                    .0;
                let (dots_pos, dots_str) = texts
                    .iter()
                    .find(|(_, s)| s.chars().all(|c| c == '.') && !s.is_empty())
                    .unwrap_or_else(|| panic!("step {step}: missing dots in {texts:?}"));
                let suffix_pos = texts
                    .iter()
                    .find(|(_, s)| s == "/25")
                    .unwrap_or_else(|| panic!("step {step}: missing /25 suffix in {texts:?}"))
                    .0;
                let expected_checked = (25 - pending).to_string();
                let checked_pos = texts
                    .iter()
                    .find(|(_, s)| s == &expected_checked)
                    .unwrap_or_else(|| {
                        panic!("step {step}: missing checked count {expected_checked} in {texts:?}")
                    })
                    .0;

                assert!(*dots_pos > label_pos);
                assert!(checked_pos > *dots_pos);
                assert!(suffix_pos > checked_pos);

                label_xs.push(label_pos);
                dots_xs.push(*dots_pos);
                suffix_xs.push(suffix_pos);
                seen_dots.push(dots_str.clone());
            }

            assert_eq!(seen_dots, vec![".", "..", "...", "."]);
            for xs in [&label_xs, &dots_xs, &suffix_xs] {
                assert!(
                    xs.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01),
                    "positions shifted (rtl={right_to_left}): {xs:?}"
                );
            }
        }
    }

    #[test]
    fn staging_tempdir_lives_under_output_directory_and_is_ignored_by_library_scan() {
        let output = tempfile::tempdir().unwrap();
        assert!(staging_tempdir(false, output.path()).unwrap().is_none());

        let staging = staging_tempdir(true, output.path())
            .unwrap()
            .expect("CBZ mode must stage under output directory");
        let staging_path = staging.path().to_path_buf();
        assert_eq!(
            staging_path.parent().unwrap(),
            output.path().join(".staging")
        );
        assert!(staging_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".rustyneko-"));
        std::fs::write(staging_path.join("001.png"), b"png").unwrap();
        assert!(collect_local_chapters(output.path()).is_empty());

        drop(staging);
        assert!(!staging_path.exists());
    }

    #[test]
    fn queue_missing_chapters_queues_only_undownloaded_in_displayed_order() {
        let mut app = App::new();
        app.selected = Some(Series {
            title: "Demo Manga".into(),
            url: "https://weebcentral.com/series/01J/demo".into(),
            cover_url: None,
            provider: Provider::WeebCentral,
            latest: String::new(),
            latest_id: String::new(),
        });
        app.chapters = vec![
            Chapter {
                title: "Chapter 10".into(),
                url: "https://weebcentral.com/chapters/10".into(),
                provider: Provider::WeebCentral,
                downloaded: false,
                publication_date: None,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
            Chapter {
                title: "Chapter 3".into(),
                url: "https://weebcentral.com/chapters/3".into(),
                provider: Provider::WeebCentral,
                downloaded: false,
                publication_date: None,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
            Chapter {
                title: "Chapter 2".into(),
                url: "https://weebcentral.com/chapters/2".into(),
                provider: Provider::WeebCentral,
                downloaded: true,
                publication_date: None,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
            Chapter {
                title: "Chapter 1".into(),
                url: "https://weebcentral.com/chapters/1".into(),
                provider: Provider::WeebCentral,
                downloaded: false,
                publication_date: None,
                scanlation_group_id: None,
                scanlation_group_name: None,
            },
        ];

        // Default Connector order: [Chapter 10, Chapter 3, Chapter 1].
        let queued = app.queue_missing_chapters();
        assert_eq!(queued, 3);
        let queued_urls: Vec<_> = app.queue.iter().map(|entry| entry.url.as_str()).collect();
        assert_eq!(
            queued_urls,
            vec![
                "https://weebcentral.com/chapters/10",
                "https://weebcentral.com/chapters/3",
                "https://weebcentral.com/chapters/1",
            ]
        );

        // Clicking again while those chapters are still queued/active must not re-queue them.
        assert_eq!(app.queue_missing_chapters(), 0);

        // ReverseConnector order: [Chapter 1, Chapter 3, Chapter 10].
        app.queue.clear();
        app.chapter_order = ChapterOrder::ReverseConnector;
        assert_eq!(app.queue_missing_chapters(), 3);
        let queued_urls: Vec<_> = app.queue.iter().map(|entry| entry.url.as_str()).collect();
        assert_eq!(
            queued_urls,
            vec![
                "https://weebcentral.com/chapters/1",
                "https://weebcentral.com/chapters/3",
                "https://weebcentral.com/chapters/10",
            ]
        );

        // Alphabetical (natural) order: [Chapter 1, Chapter 3, Chapter 10].
        app.queue.clear();
        app.chapter_order = ChapterOrder::Alphabetical;
        assert_eq!(app.queue_missing_chapters(), 3);
        let queued_urls: Vec<_> = app.queue.iter().map(|entry| entry.url.as_str()).collect();
        assert_eq!(
            queued_urls,
            vec![
                "https://weebcentral.com/chapters/1",
                "https://weebcentral.com/chapters/3",
                "https://weebcentral.com/chapters/10",
            ]
        );

        // ReverseAlphabetical (natural) order: [Chapter 10, Chapter 3, Chapter 1].
        app.queue.clear();
        app.chapter_order = ChapterOrder::ReverseAlphabetical;
        assert_eq!(app.queue_missing_chapters(), 3);
        let queued_urls: Vec<_> = app.queue.iter().map(|entry| entry.url.as_str()).collect();
        assert_eq!(
            queued_urls,
            vec![
                "https://weebcentral.com/chapters/10",
                "https://weebcentral.com/chapters/3",
                "https://weebcentral.com/chapters/1",
            ]
        );
    }
}

#[cfg(test)]
mod test_isolation {
    use super::*;

    /// Regression: `App::new()` persists bookmarks and notification state, so a
    /// test using the default paths must write inside the isolated test root
    /// instead of the user's real favorites file.
    #[test]
    fn default_app_paths_stay_out_of_the_real_user_data_folder() {
        let app = App::new();
        let root = crate::test_support::data_root();
        for path in [
            &app.bookmarks_path,
            &app.preferences_path,
            &app.notifications_path,
            &app.pending_notifications_path,
            &app.notifications_state_path,
        ] {
            assert!(
                path.starts_with(&root),
                "{} escapes the test data root {}",
                path.display(),
                root.display()
            );
        }
    }
}
