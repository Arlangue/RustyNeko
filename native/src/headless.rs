//! Optional local web dashboard for the headless manga library.
//!
//! Wire into the binary with `mod headless;` and call
//! `headless::serve("127.0.0.1:8765".parse()?).await` from a Tokio runtime.

use crate::provider::{decode_saved_series, Provider};
use crate::{connector, mangadex, mangadot};
use anyhow::{bail, Context, Result};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse},
    routing::{delete, get, post, put},
    Json, Router,
};
use image::ImageReader;
use image_webp::{ColorType as WebPColorType, EncoderParams as WebPEncoderParams, WebPEncoder};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    future::Future,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{watch, Mutex},
};
use tower_http::compression::CompressionLayer;

const HTML: &str = include_str!("headless.html");
const LOGO_PNG: &[u8] = include_bytes!("../assets/rustyneko-icon-256.png");
const MAX_POLL_INTERVAL_SECONDS: u64 = 365 * 24 * 60 * 60;
const MIN_POLL_INTERVAL_SECONDS: u64 = 60;
/// First scheduled check after boot. Short enough to catch up quickly, long
/// enough to let the HTTP server accept dashboard requests first.
const SCHEDULER_STARTUP_DELAY: Duration = Duration::from_secs(10);
/// When a check overruns its interval, wait this long before starting again
/// instead of hammering the sources in a tight loop.
const SCHEDULER_MIN_GAP: Duration = Duration::from_secs(30);

#[derive(Clone, Deserialize, Serialize)]
struct SchedulerSettings {
    poll_interval_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct RuntimeSettings {
    auto_download: bool,
    export_cbz: bool,
    mangadex_language: String,
    naming_template: String,
    log_enabled: bool,
    weebcentral_delay_ms: u64,
    mangadex_delay_ms: u64,
    mangapill_delay_ms: u64,
    mangadot_delay_ms: u64,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        let delays = ConnectorDelays::default();
        Self {
            auto_download: false,
            export_cbz: true,
            mangadex_language: "en".to_owned(),
            naming_template: "{series}/{chapter}".to_owned(),
            log_enabled: false,
            weebcentral_delay_ms: delays.for_provider(Provider::WeebCentral),
            mangadex_delay_ms: delays.for_provider(Provider::MangaDex),
            mangapill_delay_ms: delays.for_provider(Provider::MangaPill),
            mangadot_delay_ms: delays.for_provider(Provider::MangaDot),
        }
    }
}

impl RuntimeSettings {
    fn from_config(config: &HeadlessConfig) -> Self {
        let env_template = std::env::var("RUSTYNEKO_NAMING_TEMPLATE")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let naming_template = if env_template.is_empty() {
            "{series}/{chapter}".to_owned()
        } else {
            env_template
        };
        Self {
            auto_download: config.auto_download,
            export_cbz: config.export_cbz,
            mangadex_language: config
                .mangadex_language
                .clone()
                .unwrap_or_else(|| "all".to_owned()),
            naming_template,
            log_enabled: config.log_enabled,
            weebcentral_delay_ms: config.connector_delays.for_provider(Provider::WeebCentral),
            mangadex_delay_ms: config.connector_delays.for_provider(Provider::MangaDex),
            mangapill_delay_ms: config.connector_delays.for_provider(Provider::MangaPill),
            mangadot_delay_ms: config.connector_delays.for_provider(Provider::MangaDot),
        }
    }

    fn normalized(mut self) -> Result<Self> {
        self.mangadex_language = self.mangadex_language.trim().to_ascii_lowercase();
        if self.mangadex_language.is_empty() {
            self.mangadex_language = "all".to_owned();
        }
        self.naming_template = self.naming_template.trim().to_owned();
        if self.naming_template.is_empty() {
            self.naming_template = "{series}/{chapter}".to_owned();
        }
        if self.naming_template.contains("..") {
            bail!("naming template cannot contain '..'");
        }
        self.weebcentral_delay_ms = self.weebcentral_delay_ms.clamp(900, 60_000);
        self.mangadex_delay_ms = self.mangadex_delay_ms.clamp(1_600, 60_000);
        self.mangapill_delay_ms = self.mangapill_delay_ms.clamp(900, 60_000);
        self.mangadot_delay_ms = self.mangadot_delay_ms.clamp(900, 60_000);
        Ok(self)
    }

    fn mangadex_language_opt(&self) -> Option<&str> {
        let trimmed = self.mangadex_language.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            None
        } else {
            Some(trimmed)
        }
    }

    fn delay_for(&self, provider: Provider) -> u64 {
        match provider {
            Provider::WeebCentral => self.weebcentral_delay_ms.max(900),
            Provider::MangaDex => self.mangadex_delay_ms.max(1_600),
            Provider::MangaPill => self.mangapill_delay_ms.max(900),
            Provider::MangaDot => self.mangadot_delay_ms.max(900),
        }
    }

    fn apply_side_effects(&self, staging_dir: &Path) {
        crate::logger::set_enabled(self.log_enabled);
        crate::archive::set_naming_template(self.naming_template.clone());
        if self.export_cbz {
            if let Err(error) = fs::create_dir_all(staging_dir) {
                crate::logger::error(format!(
                    "could not create staging directory {}: {error}",
                    staging_dir.display()
                ));
            }
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Bookmark {
    title: String,
    url: String,
    #[serde(with = "provider_id_serde")]
    #[serde(default)]
    provider: Provider,
    #[serde(default)]
    latest: String,
    #[serde(default)]
    latest_id: String,
    /// Last chapter actually handled by a download-enabled check. It lags
    /// `latest_id` while auto-download is disabled so enabling it later still
    /// downloads the chapters found in the meantime.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    latest_downloaded_id: String,
    /// Publication date of the latest chapter, when the connector exposes one.
    #[serde(default)]
    latest_date: String,
    #[serde(default)]
    cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<PathBuf>,
}

#[derive(Clone)]
struct AppState {
    client: Client,
    cover_client: Client,
    bookmarks: Arc<Mutex<Vec<Bookmark>>>,
    /// Serializes bookmark mutations and their JSON persistence. Readers only
    /// take `bookmarks`, so a slow fsync never blocks the dashboard.
    write_lock: Arc<Mutex<()>>,
    storage_path: PathBuf,
    poll_interval: Arc<Mutex<watch::Sender<u64>>>,
    destination_roots: Arc<Vec<PathBuf>>,
    extra_destinations: Arc<Mutex<Vec<PathBuf>>>,
    config: HeadlessConfig,
    settings: Arc<Mutex<RuntimeSettings>>,
    request_gate: Arc<Mutex<()>>,
    activity: Arc<Mutex<Vec<ActivityItem>>>,
    check_progress: Arc<Mutex<CheckProgress>>,
    check_slot: CheckSlot,
    downloads: Arc<Mutex<Vec<ActiveDownload>>>,
    download_history: Arc<Mutex<Vec<DownloadHistoryItem>>>,
    next_check_at: Arc<Mutex<Option<u64>>>,
    shutdown: Arc<AtomicBool>,
}

/// Single-flight slot shared by the dashboard button and the background
/// scheduler. The lease is released by `Drop`, so even a panic inside a check
/// cannot leave the service thinking a check is still running.
#[derive(Clone, Default)]
struct CheckSlot {
    running: Arc<AtomicBool>,
}

struct CheckLease {
    running: Arc<AtomicBool>,
}

impl CheckSlot {
    /// Take the slot without waiting. `None` means another check owns it.
    fn try_acquire(&self) -> Option<CheckLease> {
        self.running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| CheckLease {
                running: self.running.clone(),
            })
    }
}

impl Drop for CheckLease {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
    }
}

const DOWNLOAD_HISTORY_LIMIT: usize = 20;

/// A chapter download in progress, shown on the web dashboard.
#[derive(Clone, Debug, Serialize)]
struct ActiveDownload {
    series: String,
    chapter: String,
    provider: &'static str,
    pages_done: usize,
    pages_total: usize,
    started_at: u64,
}

/// One completed chapter download kept in the dashboard's recent history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DownloadHistoryItem {
    series: String,
    chapter: String,
    provider: String,
    file: String,
    pages: usize,
    #[serde(default)]
    size_bytes: u64,
    downloaded_at: u64,
}

struct CompletedDownloadInfo {
    output_path: PathBuf,
    pages: usize,
    size_bytes: u64,
}

/// Shared secret guarding the dashboard and JSON API.
///
/// Unset means "no authentication", which is only safe on loopback. A set token
/// is accepted through `Authorization: Bearer`, `X-Auth-Token`, the
/// `rustyneko_token` cookie, or a `?token=` query parameter that is exchanged
/// for the cookie and then stripped from the URL.
#[derive(Clone, Default)]
struct ApiAuth {
    token: Option<Arc<str>>,
    cookie_secure: bool,
    throttle: Arc<std::sync::Mutex<AuthThrottle>>,
}

const AUTH_COOKIE: &str = "rustyneko_token";
const AUTH_HEADER: &str = "x-auth-token";
const MIN_AUTH_TOKEN_LEN: usize = 16;
const AUTH_FAILURE_LIMIT: u32 = 10;
const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);
const AUTH_BLOCK_DURATION: Duration = Duration::from_secs(60);

#[derive(Default)]
struct AuthThrottle {
    failures: u32,
    window_started: Option<Instant>,
    blocked_until: Option<Instant>,
}

impl ApiAuth {
    fn new(token: Option<String>, cookie_secure: bool) -> Self {
        let token = token
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .map(Arc::from);
        Self {
            token,
            cookie_secure,
            throttle: Arc::new(std::sync::Mutex::new(AuthThrottle::default())),
        }
    }

    fn required(&self) -> bool {
        self.token.is_some()
    }

    /// Compare digests in constant time so a wrong token cannot be guessed byte by byte.
    fn matches(&self, candidate: &str) -> bool {
        use subtle::ConstantTimeEq;

        let Some(expected) = self.token.as_deref() else {
            return false;
        };
        expected.as_bytes().ct_eq(candidate.as_bytes()).into()
    }

    /// Seconds left before another unauthenticated attempt is allowed.
    fn retry_after(&self) -> Option<u64> {
        let mut throttle = self.lock_throttle();
        let until = throttle.blocked_until?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            throttle.blocked_until = None;
            None
        } else {
            Some(remaining.as_secs().max(1))
        }
    }

    fn note_failure(&self) {
        let mut throttle = self.lock_throttle();
        let now = Instant::now();
        if throttle
            .window_started
            .is_none_or(|started| now.duration_since(started) > AUTH_FAILURE_WINDOW)
        {
            throttle.failures = 0;
            throttle.window_started = Some(now);
        }
        throttle.failures = throttle.failures.saturating_add(1);
        if throttle.failures >= AUTH_FAILURE_LIMIT {
            throttle.failures = 0;
            throttle.window_started = Some(now);
            throttle.blocked_until = Some(now + AUTH_BLOCK_DURATION);
        }
    }

    fn note_success(&self) {
        let mut throttle = self.lock_throttle();
        throttle.failures = 0;
        throttle.window_started = None;
        throttle.blocked_until = None;
    }

    fn lock_throttle(&self) -> std::sync::MutexGuard<'_, AuthThrottle> {
        self.throttle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cookie_header(&self, token: &str, max_age: u32) -> String {
        format!(
            "{AUTH_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
            if self.cookie_secure { "; Secure" } else { "" }
        )
    }
}

/// Live counters for the check running right now, polled by the dashboard so
/// the check button can show how many chapters have been inspected.
#[derive(Clone, Debug, Default, Serialize)]
struct CheckProgress {
    check_id: u64,
    #[serde(skip)]
    targeted: bool,
    active: bool,
    series_checked: usize,
    series_total: usize,
    chapters_checked: usize,
    last_report: Option<CheckReport>,
}

async fn bump_check_progress(state: &AppState, series_checked: usize, chapters: usize) {
    let mut progress = state.check_progress.lock().await;
    progress.series_checked = series_checked;
    progress.chapters_checked += chapters;
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn begin_download(state: &AppState, series: &str, chapter: &str, provider: Provider) {
    let mut downloads = state.downloads.lock().await;
    downloads.retain(|job| job.series != series || job.chapter != chapter);
    downloads.push(ActiveDownload {
        series: series.to_owned(),
        chapter: chapter.to_owned(),
        provider: provider.id(),
        pages_done: 0,
        pages_total: 0,
        started_at: unix_now(),
    });
}

async fn update_download_progress(
    state: &AppState,
    series: &str,
    chapter: &str,
    pages_done: usize,
    pages_total: usize,
) {
    let mut downloads = state.downloads.lock().await;
    if let Some(job) = downloads
        .iter_mut()
        .find(|job| job.series == series && job.chapter == chapter)
    {
        job.pages_done = pages_done;
        job.pages_total = pages_total;
    }
}

async fn finish_download(state: &AppState, series: &str, chapter: &str) {
    state
        .downloads
        .lock()
        .await
        .retain(|job| job.series != series || job.chapter != chapter);
}

fn format_downloaded_file_label(default_root: &Path, output_path: &Path) -> String {
    if !default_root.as_os_str().is_empty() {
        if let Ok(relative) = output_path.strip_prefix(default_root) {
            let text = relative.to_string_lossy();
            if !text.is_empty() {
                return text.replace('\\', "/");
            }
        }
    }
    output_path.display().to_string()
}

async fn push_download_history(
    state: &AppState,
    series: &str,
    chapter: &str,
    provider: Provider,
    info: &CompletedDownloadInfo,
) -> Vec<DownloadHistoryItem> {
    let file = format_downloaded_file_label(&state.config.download_dir, &info.output_path);
    let item = DownloadHistoryItem {
        series: series.to_owned(),
        chapter: chapter.to_owned(),
        provider: provider.id().to_owned(),
        file,
        pages: info.pages,
        size_bytes: info.size_bytes,
        downloaded_at: unix_now(),
    };
    let mut history = state.download_history.lock().await;
    history.retain(|existing| existing.file != item.file);
    history.insert(0, item);
    history.truncate(DOWNLOAD_HISTORY_LIMIT);
    history.clone()
}

async fn persist_download_history(state: &AppState, snapshot: Vec<DownloadHistoryItem>) {
    if state
        .storage_path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        let path = state.storage_path.with_file_name("download-history.json");
        let _ = tokio::task::spawn_blocking(move || write_json(&path, &snapshot)).await;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ConnectorDelays {
    pub weebcentral_ms: u64,
    pub mangadex_ms: u64,
    pub mangapill_ms: u64,
    pub mangadot_ms: u64,
}

impl Default for ConnectorDelays {
    fn default() -> Self {
        // Same defaults as the desktop ConnectorDelays.
        Self {
            weebcentral_ms: Provider::WeebCentral.default_request_delay_ms(),
            mangadex_ms: Provider::MangaDex.default_request_delay_ms(),
            mangapill_ms: Provider::MangaPill.default_request_delay_ms(),
            mangadot_ms: Provider::MangaDot.default_request_delay_ms(),
        }
    }
}

impl ConnectorDelays {
    /// Per-connector overrides. `RUSTYNEKO_REQUEST_DELAY_MS` keeps its legacy
    /// meaning (one base delay for every connector); the dedicated variables
    /// take precedence.
    fn from_env() -> Self {
        let defaults = Self::default();
        let legacy = env_u64_opt("RUSTYNEKO_REQUEST_DELAY_MS");
        let base = |fallback: u64| legacy.unwrap_or(fallback);
        Self {
            weebcentral_ms: env_u64_opt("RUSTYNEKO_WEEBCENTRAL_DELAY_MS")
                .unwrap_or_else(|| base(defaults.weebcentral_ms)),
            mangadex_ms: env_u64_opt("RUSTYNEKO_MANGADEX_DELAY_MS")
                .unwrap_or_else(|| base(defaults.mangadex_ms)),
            mangapill_ms: env_u64_opt("RUSTYNEKO_MANGAPILL_DELAY_MS")
                .unwrap_or_else(|| base(defaults.mangapill_ms)),
            mangadot_ms: env_u64_opt("RUSTYNEKO_MANGADOT_DELAY_MS")
                .unwrap_or_else(|| base(defaults.mangadot_ms)),
        }
    }

    fn for_provider(self, provider: Provider) -> u64 {
        match provider {
            Provider::WeebCentral => self.weebcentral_ms.max(900),
            Provider::MangaDex => self.mangadex_ms.max(1_600),
            Provider::MangaPill => self.mangapill_ms.max(900),
            Provider::MangaDot => self.mangadot_ms.max(900),
        }
    }
}

#[derive(Clone, Debug)]
pub struct HeadlessConfig {
    /// Polling interval. Zero disables the background scheduler.
    pub poll_interval: Duration,
    pub auto_download: bool,
    pub download_dir: PathBuf,
    /// Directory holding temporary chapter staging folders before a CBZ is
    /// published. Defaults to `<download_dir>/.staging` so the rename stays on
    /// the same volume.
    pub staging_dir: PathBuf,
    pub export_cbz: bool,
    pub request_delay: Duration,
    /// Per-connector pacing; defaults mirror the desktop preferences.
    pub connector_delays: ConnectorDelays,
    pub mangadex_language: Option<String>,
    pub log_enabled: bool,
    /// Optional shared secret required by the dashboard and JSON API.
    pub auth_token: Option<String>,
    /// Extra `Host` header values accepted in addition to loopback names.
    pub allowed_hosts: Vec<String>,
    /// Mark the authentication cookie as `Secure` (use behind TLS).
    pub cookie_secure: bool,
}

impl HeadlessConfig {
    /// Read container-friendly settings from `RUSTYNEKO_*` environment values.
    pub fn from_env() -> Result<Self> {
        let seconds = env_u64("RUSTYNEKO_POLL_SECONDS", 6 * 60 * 60);
        validate_poll_seconds(seconds)?;
        let delay_ms = env_u64("RUSTYNEKO_REQUEST_DELAY_MS", 1200).max(900);
        let mangadex_language = match std::env::var("RUSTYNEKO_MANGADEX_LANG") {
            Ok(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Err(_) => Some("en".to_owned()),
        };
        let allowed_hosts = std::env::var("RUSTYNEKO_ALLOWED_HOSTS")
            .unwrap_or_default()
            .split(',')
            .filter_map(normalize_allowed_host)
            .collect();
        let download_dir = std::env::var_os("RUSTYNEKO_DOWNLOAD_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_download_dir);
        Ok(Self {
            poll_interval: Duration::from_secs(seconds),
            auto_download: env_bool("RUSTYNEKO_AUTO_DOWNLOAD", false),
            download_dir: download_dir.clone(),
            staging_dir: std::env::var_os("RUSTYNEKO_STAGING_DIR")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| default_staging_dir(&download_dir)),
            export_cbz: env_bool("RUSTYNEKO_EXPORT_CBZ", true),
            request_delay: Duration::from_millis(delay_ms),
            connector_delays: ConnectorDelays::from_env(),
            mangadex_language,
            log_enabled: env_bool("RUSTYNEKO_LOG_ENABLED", false),
            auth_token: read_auth_token()?,
            allowed_hosts,
            cookie_secure: env_bool("RUSTYNEKO_COOKIE_SECURE", false),
        })
    }
}

/// Shared validation for the environment variable and the dashboard API:
/// zero disables polling, anything else must be at least one minute.
fn validate_poll_seconds(seconds: u64) -> Result<()> {
    if seconds != 0 && !(MIN_POLL_INTERVAL_SECONDS..=MAX_POLL_INTERVAL_SECONDS).contains(&seconds) {
        bail!(
            "poll interval must be 0 (disabled) or between {MIN_POLL_INTERVAL_SECONDS} and \
             {MAX_POLL_INTERVAL_SECONDS} seconds"
        );
    }
    Ok(())
}

/// Add up to ±5 % jitter so several containers started together do not hit the
/// same source at the same instant. The seed mixes the clock and the interval;
/// no random-number dependency is needed for a coarse spread.
fn jittered_interval(seconds: u64) -> Duration {
    if seconds == 0 {
        return Duration::ZERO;
    }
    let jitter = seconds / 20;
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64 ^ elapsed.as_secs())
        .unwrap_or_default()
        ^ seconds.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let delta = if jitter == 0 {
        0
    } else {
        (seed % (jitter.saturating_mul(2).saturating_add(1))) as i64 - jitter as i64
    };
    // Keep the API/env minimum of one minute even when the negative jitter
    // would otherwise shorten a 60 s interval.
    let floor = if seconds >= MIN_POLL_INTERVAL_SECONDS {
        MIN_POLL_INTERVAL_SECONDS
    } else {
        1
    };
    Duration::from_secs((seconds as i64 + delta).max(floor as i64) as u64)
}

/// The scheduler waits for `None` when polling is disabled, otherwise for the
/// jittered interval.
fn scheduler_wait(seconds: u64) -> Option<Duration> {
    (seconds > 0).then(|| jittered_interval(seconds))
}

/// Next run measured from the start of the previous check (start-to-start
/// cadence). An overrunning check gets a small floor instead of a busy loop.
fn next_run_start(started: tokio::time::Instant, interval: Duration) -> tokio::time::Instant {
    let deadline = started + interval;
    let now = tokio::time::Instant::now();
    if deadline <= now {
        now + SCHEDULER_MIN_GAP
    } else {
        deadline
    }
}

/// Read the shared secret from `RUSTYNEKO_AUTH_TOKEN_FILE` (Docker secrets) or
/// `RUSTYNEKO_AUTH_TOKEN`. A file wins when both are present.
fn read_auth_token() -> Result<Option<String>> {
    if let Some(path) = std::env::var_os("RUSTYNEKO_AUTH_TOKEN_FILE") {
        if !path.is_empty() {
            let path = PathBuf::from(path);
            let contents = fs::read_to_string(&path)
                .with_context(|| format!("read RUSTYNEKO_AUTH_TOKEN_FILE {}", path.display()))?;
            return Ok(Some(contents.trim_end_matches(['\r', '\n']).to_owned()));
        }
    }
    match std::env::var("RUSTYNEKO_AUTH_TOKEN") {
        // Compose injects an empty default for optional variables. Treat an
        // empty token as unset so a plain `docker compose up` does not warn
        // about authentication being disabled. A whitespace-only value is
        // still rejected by `validate_auth_config`.
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("RUSTYNEKO_AUTH_TOKEN must be valid UTF-8")
        }
    }
}

fn normalize_allowed_host(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let raw = raw.split("://").last().unwrap_or(raw);
    let raw = raw.split('/').next().unwrap_or(raw);
    let host = if let Some(rest) = raw.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        match raw.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|ch| ch.is_ascii_digit()) => host,
            _ => raw,
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Reject a configured token that would silently disable authentication or
/// break the cookie/query formats. Short tokens are tolerated on loopback only.
fn validate_auth_config(token: Option<&str>, address: SocketAddr) -> Result<()> {
    let Some(raw) = token else {
        return Ok(());
    };
    if raw.is_empty() {
        eprintln!(
            "warning: RUSTYNEKO_AUTH_TOKEN is empty; authentication is disabled. \
             Set a random token or keep the bind address on loopback."
        );
        return Ok(());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("RUSTYNEKO_AUTH_TOKEN contains only whitespace");
    }
    if !trimmed.chars().all(|ch| {
        ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~' | '+' | '/' | '=')
    }) {
        bail!(
            "RUSTYNEKO_AUTH_TOKEN must use URL- and cookie-safe characters \
             (letters, digits, '-', '_', '.', '~', '+', '/', '=')"
        );
    }
    if trimmed.len() < MIN_AUTH_TOKEN_LEN {
        eprintln!(
            "warning: RUSTYNEKO_AUTH_TOKEN is shorter than {MIN_AUTH_TOKEN_LEN} characters; \
             use a long random value before exposing the service on {address}."
        );
    }
    Ok(())
}

fn host_is_allowed(raw: &str, allowed: &[String]) -> bool {
    let raw = raw.trim();
    if raw.is_empty() {
        return false;
    }
    let without_port = if let Some(rest) = raw.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        match raw.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|ch| ch.is_ascii_digit()) => host,
            _ => raw,
        }
    };
    let host = without_port.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return ip.is_loopback();
    }
    allowed
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(&host))
}

/// Container path on Linux, and a writable per-user folder elsewhere so a
/// Windows or macOS run does not try to use `C:\downloads`.
fn default_download_dir() -> PathBuf {
    if cfg!(target_os = "linux") {
        PathBuf::from("/downloads")
    } else {
        dirs_next::download_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("RustyNeko")
    }
}

/// Keep staged pages on the downloads volume by default to avoid filling /tmp.
fn default_staging_dir(download_dir: &Path) -> PathBuf {
    download_dir.join(".staging")
}

/// Verify that a directory the service must persist into is writable.
///
/// Docker creates a missing bind-mount folder as `root:root`, while the image
/// runs as UID/GID 10001. Without this check the service started normally and
/// then lost bookmark writes and failed downloads silently. Fail the startup
/// instead and point at the ownership fix.
fn ensure_writable_dir(path: &Path, label: &str) -> Result<()> {
    let writable = fs::create_dir_all(path).and_then(|()| {
        // The create/remove probe also catches a read-only mount or a
        // filesystem the container user cannot write even though the directory
        // already exists.
        tempfile::Builder::new()
            .prefix(".rustyneko-write-test-")
            .tempfile_in(path)
            .map(|_| ())
    });
    if let Err(error) = writable {
        bail!(
            "{label} {} is not writable: {error}. On Linux, Docker creates a missing \
             bind-mount folder as root while the container runs as UID/GID 10001. Run \
             `sudo chown -R 10001:10001 <host folder>` before starting, or uncomment \
             `user:` in docker-compose.yml and set PUID/PGID to your own IDs. See \
             docs/DOCKER.md.",
            path.display()
        );
    }
    Ok(())
}

/// Parent directory that receives a JSON/archive file, matching `write_json`'s
/// handling of a path without a directory component.
fn containing_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Create a uniquely named chapter staging folder. Keeping it under
/// `RUSTYNEKO_STAGING_DIR` (by default `/downloads/.staging`) avoids filling the
/// container's small `/tmp` tmpfs with page images.
fn staging_tempdir_for(export_cbz: bool, staging_dir: &Path) -> Result<Option<tempfile::TempDir>> {
    if !export_cbz {
        return Ok(None);
    }
    fs::create_dir_all(staging_dir)
        .with_context(|| format!("create staging directory {}", staging_dir.display()))?;
    tempfile::Builder::new()
        .prefix(".rustyneko-")
        .tempdir_in(staging_dir)
        .map(Some)
        .with_context(|| {
            format!(
                "create chapter staging directory in {}",
                staging_dir.display()
            )
        })
}

#[cfg(test)]
fn staging_tempdir(config: &HeadlessConfig) -> Result<Option<tempfile::TempDir>> {
    staging_tempdir_for(config.export_cbz, &config.staging_dir)
}

/// Remove staging folders abandoned by a previous crash. Only entries older
/// than a day are removed, so a concurrent process staging a chapter is never
/// disturbed.
fn cleanup_stale_staging(staging_dir: &Path) {
    const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
    let Ok(entries) = fs::read_dir(staging_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(".rustyneko-")
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > MAX_AGE);
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
struct CheckReport {
    updated: usize,
    unchanged: usize,
    initialized: usize,
    downloaded: usize,
    errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ActivityItem {
    series: String,
    chapter: String,
    state: String,
    detail: String,
    updated_at: u64,
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(with = "provider_id_serde")]
    #[serde(default)]
    provider: Provider,
}

#[derive(Deserialize)]
struct AddBookmark {
    title: String,
    url: String,
    #[serde(with = "provider_id_serde")]
    #[serde(default)]
    provider: Provider,
    #[serde(default)]
    cover_url: Option<String>,
    #[serde(default)]
    destination: Option<PathBuf>,
}

#[derive(Deserialize)]
struct DestinationInput {
    path: PathBuf,
}

#[derive(Deserialize)]
struct BookmarkDestination {
    destination: Option<PathBuf>,
}

#[derive(Serialize)]
struct SearchResult {
    title: String,
    url: String,
    #[serde(with = "provider_id_serde")]
    provider: Provider,
    cover_url: Option<String>,
    bookmarked: bool,
}

mod provider_id_serde {
    use crate::provider::Provider;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(provider: &Provider, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(provider.id())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Provider, D::Error>
    where
        D: Deserializer<'de>,
    {
        match String::deserialize(deserializer)?.as_str() {
            "weebcentral" | "weeb_central" => Ok(Provider::WeebCentral),
            "mangadex" | "manga_dex" => Ok(Provider::MangaDex),
            "mangapill" | "manga_pill" => Ok(Provider::MangaPill),
            "mangadot" | "manga_dot" => Ok(Provider::MangaDot),
            value => Err(serde::de::Error::custom(format!(
                "unsupported provider `{value}`"
            ))),
        }
    }
}

#[derive(Clone)]
struct RemoteChapter {
    id: String,
    title: String,
    url: Option<Url>,
    mangadex: Option<mangadex::Chapter>,
    published_at: Option<String>,
}

/// Start the web UI and scheduled manga checks using explicit container config.
/// Pass no address for loopback-only `127.0.0.1:8765`; a CLI may pass `0.0.0.0`
/// to make the dashboard reachable through a container port mapping.
pub async fn serve_with_config(address: Option<SocketAddr>, config: HeadlessConfig) -> Result<()> {
    let address = address.unwrap_or(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8765));
    validate_auth_config(config.auth_token.as_deref(), address)?;
    let storage_path = bookmarks_path();
    // Fail before serving when the mounted volumes are read-only for the
    // container user (a fresh Linux install with root-owned bind mounts).
    ensure_writable_dir(containing_directory(&storage_path), "data directory")?;
    ensure_writable_dir(&config.download_dir, "download directory")?;
    let bookmarks = read_bookmarks(&storage_path)?;
    let saved_schedule: Option<SchedulerSettings> =
        read_json(&storage_path.with_file_name("scheduler.json"))?;
    let initial_interval = saved_schedule
        .map(|settings| settings.poll_interval_seconds)
        .filter(|seconds| validate_poll_seconds(*seconds).is_ok())
        .unwrap_or(config.poll_interval.as_secs())
        .min(MAX_POLL_INTERVAL_SECONDS);
    let (poll_interval, schedule) = watch::channel(initial_interval);
    let extra_destinations = read_list(&storage_path.with_file_name("destinations.json"))?;
    let destination_roots = std::env::var_os("RUSTYNEKO_DESTINATION_ROOTS")
        .map(|value| {
            std::env::split_paths(&value)
                .filter(|path| path.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let client = Client::builder()
        .user_agent("Mozilla/5.0 (compatible; RustyNeko/0.1)")
        .timeout(Duration::from_secs(30))
        .build()?;
    let cover_client = Client::builder()
        .user_agent("Mozilla/5.0 (compatible; RustyNeko/0.1)")
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let saved_settings: Option<RuntimeSettings> =
        read_json(&storage_path.with_file_name("settings.json"))?;
    let runtime_settings = match saved_settings {
        Some(saved) => saved
            .normalized()
            .unwrap_or_else(|_| RuntimeSettings::from_config(&config)),
        None => RuntimeSettings::from_config(&config),
    };
    if runtime_settings.export_cbz {
        ensure_writable_dir(&config.staging_dir, "staging directory")?;
    }
    runtime_settings.apply_side_effects(&config.staging_dir);
    let mut initial_activity: Vec<ActivityItem> =
        read_json(&storage_path.with_file_name("activity.json"))
            .ok()
            .flatten()
            .unwrap_or_default();
    initial_activity.truncate(80);
    let mut initial_download_history: Vec<DownloadHistoryItem> =
        read_json(&storage_path.with_file_name("download-history.json"))
            .ok()
            .flatten()
            .unwrap_or_default();
    initial_download_history.truncate(DOWNLOAD_HISTORY_LIMIT);
    if runtime_settings.export_cbz && fs::create_dir_all(&config.staging_dir).is_ok() {
        cleanup_stale_staging(&config.staging_dir);
    }
    let state = AppState {
        client,
        cover_client,
        bookmarks: Arc::new(Mutex::new(bookmarks)),
        write_lock: Arc::new(Mutex::new(())),
        storage_path,
        poll_interval: Arc::new(Mutex::new(poll_interval)),
        destination_roots: Arc::new(destination_roots),
        extra_destinations: Arc::new(Mutex::new(extra_destinations)),
        config,
        settings: Arc::new(Mutex::new(runtime_settings)),
        request_gate: Arc::new(Mutex::new(())),
        activity: Arc::new(Mutex::new(initial_activity)),
        check_progress: Arc::new(Mutex::new(CheckProgress::default())),
        check_slot: CheckSlot::default(),
        downloads: Arc::new(Mutex::new(Vec::new())),
        download_history: Arc::new(Mutex::new(initial_download_history)),
        next_check_at: Arc::new(Mutex::new(None)),
        shutdown: Arc::new(AtomicBool::new(false)),
    };
    let auth = ApiAuth::new(state.config.auth_token.clone(), state.config.cookie_secure);
    if !state.config.allowed_hosts.is_empty() {
        crate::logger::info(format!(
            "RustyNeko accepts extra Host values: {}",
            state.config.allowed_hosts.join(", ")
        ));
    }
    if auth.required() && !address.ip().is_loopback() {
        crate::logger::info(format!(
            "RustyNeko API on {address} requires the configured token"
        ));
    }
    if !auth.required() && !address.ip().is_loopback() {
        let warning = format!(
            "RustyNeko is listening on {address} without authentication. \
             Set RUSTYNEKO_AUTH_TOKEN or keep the bind address on loopback."
        );
        eprintln!("warning: {warning}");
        crate::logger::info(&warning);
    }
    let app = build_router(state.clone(), auth);
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("bind local web dashboard at {address}"))?;
    println!("RustyNeko web dashboard: http://{address}/");
    crate::logger::info(format!("RustyNeko web dashboard: http://{address}/"));
    tokio::spawn(run_scheduler(state.clone(), schedule));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(state.shutdown.clone()))
        .await
        .context("serve local dashboard")?;
    // Give an in-flight check a bounded chance to notice the shutdown flag and
    // release its lease before the runtime drops the remaining tasks.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        if state.check_slot.try_acquire().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

async fn shutdown_signal(shutdown: Arc<AtomicBool>) {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    shutdown.store(true, Ordering::Release);
}

async fn set_next_check_at(state: &AppState, instant: Option<tokio::time::Instant>) {
    let next = instant.map(|target| {
        let remaining = target.saturating_duration_since(tokio::time::Instant::now());
        unix_now().saturating_add(remaining.as_secs())
    });
    *state.next_check_at.lock().await = next;
}

async fn run_scheduler(state: AppState, mut schedule: watch::Receiver<u64>) {
    // Do not wait a full interval for the first run after a restart.
    let mut next_start = tokio::time::Instant::now() + SCHEDULER_STARTUP_DELAY;
    loop {
        if state.shutdown.load(Ordering::Acquire) {
            set_next_check_at(&state, None).await;
            return;
        }
        let seconds = *schedule.borrow_and_update();
        if seconds == 0 {
            set_next_check_at(&state, None).await;
            // Polling is disabled; block until the operator enables it again.
            if schedule.changed().await.is_err() {
                return;
            }
            let seconds = *schedule.borrow_and_update();
            if scheduler_wait(seconds).is_some() {
                // Re-enabling polling from the dashboard should not wait a full
                // interval before the first check.
                next_start = tokio::time::Instant::now() + SCHEDULER_STARTUP_DELAY;
            }
            continue;
        }

        set_next_check_at(&state, Some(next_start)).await;
        tokio::select! {
            biased;
            changed = schedule.changed() => {
                if changed.is_err() {
                    set_next_check_at(&state, None).await;
                    return;
                }
                let seconds = *schedule.borrow_and_update();
                if let Some(interval) = scheduler_wait(seconds) {
                    // An interval change takes effect for the next start,
                    // without waiting for the current check (if any).
                    next_start = tokio::time::Instant::now() + interval;
                }
                continue;
            }
            _ = tokio::time::sleep_until(next_start) => {}
        }

        set_next_check_at(&state, None).await;
        let started = tokio::time::Instant::now();
        // Same entry point as the dashboard button: a check already running
        // (manual or scheduled) simply skips this turn.
        let check = run_check_once(&state, None);
        tokio::pin!(check);
        // Keep reacting to settings changes while the check runs, so a new
        // interval already applies to the next start.
        let mut interval = scheduler_wait(seconds).unwrap_or_default();
        loop {
            tokio::select! {
                biased;
                changed = schedule.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let seconds = *schedule.borrow_and_update();
                    interval = scheduler_wait(seconds).unwrap_or_default();
                }
                report = &mut check => {
                    if let Some(report) = report {
                        let summary = format!(
                            "Scheduled manga check: {} updated, {} unchanged, {} downloaded, {} errors",
                            report.updated,
                            report.unchanged,
                            report.downloaded,
                            report.errors.len()
                        );
                        println!("{summary}");
                        crate::logger::info(&summary);
                    }
                    break;
                }
            }
        }
        // Start-to-start cadence: a slow check does not push every later run.
        next_start = next_run_start(started, interval);
    }
}

fn build_router(state: AppState, auth: ApiAuth) -> Router {
    let allowed_hosts = Arc::new(state.config.allowed_hosts.clone());
    let protected = Router::new()
        .route("/", get(index))
        .route("/api/health", get(health))
        .route("/api/settings", get(get_settings).put(update_settings))
        .route("/api/settings/scheduler", put(update_scheduler))
        .route("/api/bookmarks", get(get_bookmarks))
        .route("/api/covers/{provider}/{id}", get(get_cover))
        .route("/api/bookmarks", post(add_bookmark))
        .route(
            "/api/destinations",
            get(get_destinations).post(add_destination),
        )
        .route(
            "/api/bookmarks/{provider}/{id}/destination",
            put(update_bookmark_destination),
        )
        .route("/api/bookmarks/import", post(import_hakuneko_bookmarks))
        .route(
            "/api/bookmarks/import-rustyneko",
            post(import_rustyneko_bookmarks),
        )
        .route(
            "/api/bookmarks/import-tachibk",
            post(import_mihon_tachibk_bookmarks).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/api/bookmarks/{id}", delete(remove_bookmark))
        .route(
            "/api/bookmarks/{provider}/{id}",
            delete(remove_bookmark_by_provider),
        )
        .route("/api/search", get(search_manga))
        .route("/api/activity", get(get_activity))
        .route("/api/check", post(check_bookmarks))
        .route("/api/check/progress", get(check_progress))
        .route("/api/downloads", get(downloads))
        .route("/api/downloads/history", get(download_history))
        .route("/api/library", get(list_library))
        .route("/api/library/pages", get(library_cbz_pages))
        .route("/api/library/page", get(library_cbz_page))
        .route("/api/auth/logout", post(logout))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(auth, require_auth));

    Router::new()
        .route("/healthz", get(liveness))
        .route("/assets/logo.png", get(logo_png))
        .merge(protected)
        .layer(middleware::from_fn_with_state(
            allowed_hosts,
            require_allowed_host,
        ))
        .layer(middleware::from_fn(security_headers))
        .layer(CompressionLayer::new())
        .with_state(state)
}

async fn liveness() -> &'static str {
    "ok"
}

async fn logo_png() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        LOGO_PNG,
    )
}

async fn logout(State(state): State<AppState>) -> impl IntoResponse {
    let secure = if state.config.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("{AUTH_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}");
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)])
}

/// Add hardening headers to every response, including authentication failures.
async fn security_headers(request: axum::extract::Request, next: Next) -> axum::response::Response {
    const HEADERS: [(&str, &str); 5] = [
        (
            "content-security-policy",
            "default-src 'self'; img-src 'self' https: data:; style-src 'self' 'unsafe-inline'; \
             script-src 'self' 'unsafe-inline'; connect-src 'self'; font-src 'self'; \
             object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        (
            "permissions-policy",
            "geolocation=(), camera=(), microphone=()",
        ),
    ];

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in HEADERS {
        headers
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

/// Reject foreign `Host` values so a malicious page cannot reach the local API
/// through DNS rebinding. Missing `Host` is tolerated for HTTP/1.0-style clients.
async fn require_allowed_host(
    State(allowed): State<Arc<Vec<String>>>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    if let Some(value) = request.headers().get(header::HOST) {
        let Ok(host) = value.to_str() else {
            return (StatusCode::MISDIRECTED_REQUEST, "invalid Host header").into_response();
        };
        if !host_is_allowed(host, &allowed) {
            return (StatusCode::MISDIRECTED_REQUEST, "unexpected Host header").into_response();
        }
    }
    let cross_site = request
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        == Some("cross-site");
    if cross_site && !matches!(request.method().as_str(), "GET" | "HEAD" | "OPTIONS") {
        return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
    }
    next.run(request).await
}

/// Reject unauthenticated requests when a token is configured.
async fn require_auth(
    State(auth): State<ApiAuth>,
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    if !auth.required() {
        return next.run(request).await;
    }
    if bearer_matches(&auth, &request) || cookie_matches(&auth, &request) {
        auth.note_success();
        return next.run(request).await;
    }
    // A browser cannot send a header on navigation, so a `?token=` link trades
    // the secret for a cookie and redirects to the same URL without it.
    if let Some((candidate, location)) = query_token(&request) {
        if auth.matches(&candidate) {
            auth.note_success();
            let cookie = auth.cookie_header(&candidate, 31_536_000);
            return (
                StatusCode::SEE_OTHER,
                [(header::LOCATION, location), (header::SET_COOKIE, cookie)],
            )
                .into_response();
        }
    }
    if let Some(seconds) = auth.retry_after() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, seconds.to_string())],
            "too many authentication failures",
        )
            .into_response();
    }
    auth.note_failure();
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "authentication required",
    )
        .into_response()
}

fn bearer_matches(auth: &ApiAuth, request: &axum::extract::Request) -> bool {
    let header_token = request
        .headers()
        .get(AUTH_HEADER)
        .and_then(|value| value.to_str().ok());
    if header_token.is_some_and(|token| auth.matches(token)) {
        return true;
    }
    let Some(bearer) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    bearer
        .strip_prefix("Bearer ")
        .or_else(|| bearer.strip_prefix("bearer "))
        .is_some_and(|token| auth.matches(token.trim()))
}

fn cookie_matches(auth: &ApiAuth, request: &axum::extract::Request) -> bool {
    let Some(cookies) = request
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    cookies.split(';').any(|pair| {
        pair.trim()
            .split_once('=')
            .is_some_and(|(name, value)| name.trim() == AUTH_COOKIE && auth.matches(value.trim()))
    })
}

/// Extract `?token=…` and the URL that results from removing it.
fn query_token(request: &axum::extract::Request) -> Option<(String, String)> {
    let query = request.uri().query()?;
    let mut token = None;
    let mut kept = Vec::new();
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("token", value)) if !value.is_empty() => token = Some(value.to_owned()),
            _ if !pair.is_empty() => kept.push(pair),
            _ => {}
        }
    }
    let token = token?;
    let mut location = request.uri().path().to_owned();
    if !kept.is_empty() {
        location.push('?');
        location.push_str(&kept.join("&"));
    }
    Some((token, location))
}

fn rendered_index() -> &'static str {
    static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PAGE.get_or_init(|| {
        HTML.replace("__RUSTYNEKO_VERSION__", env!("CARGO_PKG_VERSION"))
            .replace(
                "__RUSTYNEKO_BUILD_DATE__",
                option_env!("RUSTYNEKO_BUILD_DATE").unwrap_or("unknown"),
            )
    })
}

async fn index() -> Html<&'static str> {
    Html(rendered_index())
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let (cached_covers, cover_bytes) = cover_cache_stats(&state.storage_path);
    let poll_interval = *state.poll_interval.lock().await.borrow();
    let settings = state.settings.lock().await.clone();
    let next_check_at = *state.next_check_at.lock().await;
    Json(serde_json::json!({
        "ok": true,
        "product": "RustyNeko",
        "connector": "weebcentral, mangadex, mangapill, mangadot",
        "poll_interval_seconds": poll_interval,
        "next_check_at": next_check_at,
        "auto_download": settings.auto_download,
        "export_cbz": settings.export_cbz,
        "mangadex_language": settings.mangadex_language,
        "naming_template": settings.naming_template,
        "log_enabled": settings.log_enabled,
        "download_directory": state.config.download_dir,
        "data_directory": state.storage_path.parent(),
        "cached_covers": cached_covers,
        "cover_cache_bytes": cover_bytes,
        "request_delay_ms": state.config.request_delay.as_millis(),
        "provider_delays_ms": {
            "weebcentral": settings.delay_for(Provider::WeebCentral),
            "mangadex": settings.delay_for(Provider::MangaDex),
            "mangapill": settings.delay_for(Provider::MangaPill),
            "mangadot": settings.delay_for(Provider::MangaDot),
        },
        "auth_required": state
            .config
            .auth_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty()),
    }))
}

async fn get_settings(State(state): State<AppState>) -> Json<RuntimeSettings> {
    Json(state.settings.lock().await.clone())
}

async fn update_settings(
    State(state): State<AppState>,
    Json(incoming): Json<RuntimeSettings>,
) -> axum::response::Response {
    let normalized = match incoming.normalized() {
        Ok(settings) => settings,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let write_guard = state.write_lock.lock().await;
    let path = state.storage_path.with_file_name("settings.json");
    let to_write = normalized.clone();
    let saved = tokio::task::spawn_blocking(move || write_json(&path, &to_write))
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("join settings write task: {error}")));
    if let Err(error) = saved {
        drop(write_guard);
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    normalized.apply_side_effects(&state.config.staging_dir);
    *state.settings.lock().await = normalized.clone();
    drop(write_guard);
    Json(normalized).into_response()
}

async fn update_scheduler(
    State(state): State<AppState>,
    Json(settings): Json<SchedulerSettings>,
) -> axum::response::Response {
    let seconds = settings.poll_interval_seconds;
    if let Err(error) = validate_poll_seconds(seconds) {
        crate::logger::error(format!("invalid scheduler interval: {error}"));
        return json_error(
            StatusCode::BAD_REQUEST,
            "Indiquez zéro ou un intervalle entre une minute et un an.",
        );
    }
    // Serialize writers and keep the scheduler watcher lock out of the fsync so
    // a slow data volume cannot stall the background checks or the dashboard.
    let write_guard = state.write_lock.lock().await;
    let path = state.storage_path.with_file_name("scheduler.json");
    let to_write = settings.clone();
    let saved = tokio::task::spawn_blocking(move || write_json(&path, &to_write))
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("join scheduler write task: {error}")));
    if let Err(error) = saved {
        drop(write_guard);
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    let schedule = state.poll_interval.lock().await;
    schedule.send_if_modified(|current| {
        if *current == seconds {
            return false;
        }
        *current = seconds;
        true
    });
    drop(schedule);
    drop(write_guard);
    Json(settings).into_response()
}

async fn get_bookmarks(State(state): State<AppState>) -> Json<Vec<Bookmark>> {
    let mut bookmarks = state.bookmarks.lock().await.clone();
    sort_bookmarks(&mut bookmarks);
    for bookmark in &mut bookmarks {
        if bookmark.provider != Provider::MangaDex
            && bookmark
                .cover_url
                .as_deref()
                .is_some_and(|url| validated_cover_url(bookmark.provider, url).is_some())
        {
            if let Ok(id) = provider_series_id(bookmark.provider, &bookmark.url) {
                bookmark.cover_url = Some(format!("/api/covers/{}/{}", bookmark.provider.id(), id));
            } else {
                bookmark.cover_url = None;
            }
        } else {
            // MangaDex artwork is intentionally not fetched or exposed.
            bookmark.cover_url = None;
        }
    }
    Json(bookmarks)
}

async fn get_cover(
    State(state): State<AppState>,
    AxumPath((provider, id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let Some(provider) = parse_provider(&provider) else {
        return (StatusCode::NOT_FOUND, "cover not found").into_response();
    };
    let (cache_path, cover_url) = {
        let bookmarks = state.bookmarks.lock().await;
        let Some(bookmark) = bookmarks.iter().find(|bookmark| {
            bookmark.provider == provider
                && provider_series_id(bookmark.provider, &bookmark.url)
                    .ok()
                    .as_deref()
                    == Some(id.as_str())
        }) else {
            return (StatusCode::NOT_FOUND, "cover not found").into_response();
        };
        let Some(raw_url) = bookmark.cover_url.as_deref() else {
            return (StatusCode::NOT_FOUND, "cover not found").into_response();
        };
        let Some(url) = validated_cover_url(provider, raw_url) else {
            return (StatusCode::NOT_FOUND, "cover not found").into_response();
        };
        (
            cover_cache_path(&state.storage_path, provider, &id, url.as_str()),
            url,
        )
    };

    let read_path = cache_path.clone();
    if let Ok(Ok(bytes)) = tokio::task::spawn_blocking(move || fs::read(&read_path)).await {
        return cover_response(bytes, if_none_match.as_deref());
    }

    // Cover requests use the same gate as source searches and scans. Once the
    // image is stored locally, further dashboard loads make no source request.
    let gate = state.request_gate.lock().await;
    let read_path = cache_path.clone();
    if let Ok(Ok(bytes)) = tokio::task::spawn_blocking(move || fs::read(&read_path)).await {
        return cover_response(bytes, if_none_match.as_deref());
    }
    tokio::time::sleep(provider_delay(&state, provider).await).await;
    let response = match state.cover_client.get(cover_url).send().await {
        Ok(response) if response.status().is_success() => response,
        _ => return (StatusCode::BAD_GATEWAY, "cover source unavailable").into_response(),
    };
    if response
        .content_length()
        .is_some_and(|length| length > MAX_COVER_DOWNLOAD_BYTES)
    {
        return (StatusCode::PAYLOAD_TOO_LARGE, "cover image too large").into_response();
    }
    let mut response = response;
    let mut source = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if source.len() + chunk.len() > MAX_COVER_DOWNLOAD_BYTES as usize {
                    return (StatusCode::PAYLOAD_TOO_LARGE, "cover image too large")
                        .into_response();
                }
                source.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return (StatusCode::BAD_GATEWAY, "cover source unavailable").into_response(),
        }
    }
    drop(gate);

    let write_path = cache_path.clone();
    let result = tokio::task::spawn_blocking(
        move || -> std::result::Result<Vec<u8>, (StatusCode, &'static str)> {
            let encoded = encode_cover_webp(&source)
                .map_err(|_| (StatusCode::UNPROCESSABLE_ENTITY, "invalid cover image"))?;
            if let Some(parent) = write_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cover cache unavailable"))?;
                let mut temp = tempfile::NamedTempFile::new_in(parent)
                    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cover cache unavailable"))?;
                // Cover files are a regenerable cache: no fsync, the rename is
                // enough to publish a complete file.
                temp.write_all(&encoded)
                    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cover cache unavailable"))?;
                temp.persist(&write_path)
                    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "cover cache unavailable"))?;
            }
            Ok(encoded)
        },
    )
    .await;
    match result {
        Ok(Ok(encoded)) => cover_response(encoded, if_none_match.as_deref()),
        Ok(Err((status, message))) => (status, message).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "cover cache unavailable").into_response(),
    }
}

const MAX_COVER_DOWNLOAD_BYTES: u64 = 10 * 1024 * 1024;
const MAX_COVER_PIXELS: u64 = 40_000_000;
/// Per-page ceiling for chapter downloads. Pages larger than this are rejected
/// before decoding so a hostile page cannot exhaust memory or disk.
const MAX_PAGE_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// Refuse pathological chapter listings that would otherwise run for days.
const MAX_PAGES_PER_CHAPTER: usize = 1_000;

fn encode_cover_webp(source: &[u8]) -> Result<Vec<u8>> {
    use std::io::Cursor;

    anyhow::ensure!(
        !source.is_empty() && source.len() <= MAX_COVER_DOWNLOAD_BYTES as usize,
        "invalid cover size"
    );
    let reader = ImageReader::new(Cursor::new(source)).with_guessed_format()?;
    let (width, height) = reader.into_dimensions()?;
    anyhow::ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_COVER_PIXELS,
        "cover dimensions exceed limit"
    );
    let image = ImageReader::new(Cursor::new(source))
        .with_guessed_format()?
        .decode()?;
    let thumbnail = image.thumbnail(360, 540).to_rgba8();
    let mut encoded = Vec::new();
    let mut encoder = WebPEncoder::new(&mut encoded);
    let mut params = WebPEncoderParams::default();
    params.use_lossy = true;
    params.lossy_quality = 80;
    encoder.set_params(params);
    encoder.encode(
        thumbnail.as_raw(),
        thumbnail.width(),
        thumbnail.height(),
        WebPColorType::Rgba8,
    )?;
    Ok(encoded)
}

fn cover_response(bytes: Vec<u8>, if_none_match: Option<&str>) -> axum::response::Response {
    let etag = cover_etag(&bytes);
    let not_modified = if_none_match.is_some_and(|value| etag_matches(value, &etag));
    let body = if not_modified { Vec::new() } else { bytes };
    axum::response::Response::builder()
        .status(if not_modified {
            StatusCode::NOT_MODIFIED
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "image/webp")
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ETAG, etag)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn cover_etag(bytes: &[u8]) -> String {
    format!("\"{:016x}-{:x}\"", fnv1a_64(bytes), bytes.len())
}

/// RFC 7232 comparison accepts `*`, a comma-separated list, and weak tags.
fn etag_matches(header_value: &str, etag: &str) -> bool {
    header_value.split(',').map(str::trim).any(|candidate| {
        candidate == "*" || candidate == etag || candidate.strip_prefix("W/") == Some(etag)
    })
}

fn parse_provider(raw: &str) -> Option<Provider> {
    match raw {
        "weebcentral" => Some(Provider::WeebCentral),
        "mangadex" => Some(Provider::MangaDex),
        "mangapill" => Some(Provider::MangaPill),
        "mangadot" => Some(Provider::MangaDot),
        _ => None,
    }
}

fn validated_cover_url(provider: Provider, raw: &str) -> Option<Url> {
    let cover = Url::parse(raw).ok()?;
    if cover.scheme() != "https" || !cover.username().is_empty() || cover.password().is_some() {
        return None;
    }
    let allowed_host = match provider {
        Provider::WeebCentral => matches!(
            cover.host_str(),
            Some("temp.compsci88.com" | "weebcentral.com")
        ),
        Provider::MangaPill => matches!(
            cover.host_str(),
            Some("cdn.readdetectiveconan.com" | "mangapill.com")
        ),
        Provider::MangaDex => false,
        Provider::MangaDot => matches!(cover.host_str(), Some("mangadot.net" | "mangadot.to")),
    };
    allowed_host.then_some(cover)
}

fn cover_cache_path(
    storage_path: &std::path::Path,
    provider: Provider,
    id: &str,
    cover_url: &str,
) -> PathBuf {
    let safe_id = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    // The source URL is part of the cache key: when a connector rotates its
    // artwork the old file is simply no longer requested.
    let url_hash = fnv1a_64(cover_url.as_bytes());
    storage_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("covers")
        .join(format!("{}-{safe_id}-{url_hash:016x}.webp", provider.id()))
}

/// Stable FNV-1a hash. Used for cache keys and ETags; a crate dependency would
/// be overkill for a non-cryptographic 64-bit digest.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn cover_cache_stats(storage_path: &std::path::Path) -> (usize, u64) {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    // `/api/health` may be polled by orchestrators; avoid walking the whole
    // cover directory on every request.
    type CoverStatsCache = Mutex<Option<(PathBuf, Instant, (usize, u64))>>;
    static CACHE: OnceLock<CoverStatsCache> = OnceLock::new();

    let directory = storage_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("covers");
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_directory, fetched_at, stats)) = guard.as_ref() {
            if cached_directory == &directory && fetched_at.elapsed() < Duration::from_secs(30) {
                return *stats;
            }
        }
    }

    let stats = match fs::read_dir(&directory) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                (metadata.is_file() && entry.path().extension().is_some_and(|ext| ext == "webp"))
                    .then_some(metadata.len())
            })
            .fold((0usize, 0u64), |(count, bytes), size| {
                (count + 1, bytes.saturating_add(size))
            }),
        Err(_) => (0, 0),
    };
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((directory, Instant::now(), stats));
    }
    stats
}

async fn search_manga(
    State(state): State<AppState>,
    Query(params): Query<SearchQuery>,
) -> impl IntoResponse {
    let query = params.q.trim();
    if query.is_empty() || query.len() > 200 {
        return (StatusCode::BAD_REQUEST, Json(Vec::<SearchResult>::new())).into_response();
    }
    let _gate = state.request_gate.lock().await;
    if params.provider == Provider::WeebCentral {
        tokio::time::sleep(provider_delay(&state, params.provider).await).await;
        let url = match Url::parse_with_params(
            "https://weebcentral.com/search/data",
            &[
                ("text", query),
                ("sort", "Best Match"),
                ("order", "Ascending"),
                ("official", "Any"),
                ("display_mode", "Full Display"),
                ("limit", "32"),
                ("offset", "0"),
            ],
        ) {
            Ok(url) => url,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, Json(Vec::<SearchResult>::new())).into_response()
            }
        };
        let response = state
            .client
            .get(url.clone())
            .header(header::REFERER, "https://weebcentral.com/")
            .header("hx-request", "true")
            .header("hx-current-url", "https://weebcentral.com/search")
            .send()
            .await;
        let body = match response.and_then(reqwest::Response::error_for_status) {
            Ok(response) => match response.text().await {
                Ok(body) => body,
                Err(_) => {
                    return (StatusCode::BAD_GATEWAY, Json(Vec::<SearchResult>::new()))
                        .into_response()
                }
            },
            Err(_) => {
                return (StatusCode::BAD_GATEWAY, Json(Vec::<SearchResult>::new())).into_response()
            }
        };
        let known_ids: std::collections::HashSet<String> = state
            .bookmarks
            .lock()
            .await
            .iter()
            .filter(|bookmark| bookmark.provider == Provider::WeebCentral)
            .filter_map(|bookmark| series_id(&bookmark.url).ok())
            .collect();
        let parsed = match connector::parse_search_results(&body, &url) {
            Ok(results) => results,
            Err(_) => {
                return (StatusCode::BAD_GATEWAY, Json(Vec::<SearchResult>::new())).into_response()
            }
        };
        let results = parsed
            .into_iter()
            .filter_map(|manga| {
                let id = series_id(&manga.url).ok()?;
                Some(SearchResult {
                    title: manga.title,
                    url: manga.url,
                    provider: Provider::WeebCentral,
                    cover_url: manga.cover_url,
                    bookmarked: known_ids.contains(&id),
                })
            })
            .collect::<Vec<_>>();
        return (StatusCode::OK, Json(results)).into_response();
    }

    if params.provider == Provider::MangaPill {
        tokio::time::sleep(provider_delay(&state, params.provider).await).await;
        let manga = match crate::mangapill::search(&state.client, query, 32).await {
            Ok(results) => results,
            Err(error) => {
                eprintln!("MangaPill search failed: {error:#}");
                return (StatusCode::BAD_GATEWAY, Json(Vec::<SearchResult>::new())).into_response();
            }
        };
        let known_ids: std::collections::HashSet<String> = state
            .bookmarks
            .lock()
            .await
            .iter()
            .filter(|bookmark| bookmark.provider == Provider::MangaPill)
            .filter_map(|bookmark| provider_series_id(bookmark.provider, &bookmark.url).ok())
            .collect();
        let results = manga
            .into_iter()
            .map(|manga| {
                let id = manga
                    .url
                    .path_segments()
                    .and_then(|mut segments| segments.nth(1))
                    .unwrap_or_default()
                    .to_owned();
                SearchResult {
                    title: manga.title,
                    url: manga.url.to_string(),
                    provider: Provider::MangaPill,
                    cover_url: manga.cover_url.map(|url| url.to_string()),
                    bookmarked: known_ids.contains(&id),
                }
            })
            .collect::<Vec<_>>();
        return (StatusCode::OK, Json(results)).into_response();
    }

    if params.provider == Provider::MangaDot {
        tokio::time::sleep(provider_delay(&state, params.provider).await).await;
        let mangas = match mangadot::search(&state.client, query, 32).await {
            Ok(results) => results,
            Err(error) => {
                eprintln!("{} search failed: {error:#}", params.provider.label());
                return (StatusCode::BAD_GATEWAY, Json(Vec::<SearchResult>::new())).into_response();
            }
        };
        let known_ids: std::collections::HashSet<String> = state
            .bookmarks
            .lock()
            .await
            .iter()
            .filter(|bookmark| bookmark.provider == params.provider)
            .filter_map(|bookmark| provider_series_id(bookmark.provider, &bookmark.url).ok())
            .collect();
        let results = mangas
            .into_iter()
            .map(|manga| {
                let id =
                    provider_series_id(params.provider, manga.url.as_str()).unwrap_or_default();
                let (title, url, cover_url) = (manga.title, manga.url, manga.cover_url);
                SearchResult {
                    title,
                    url: url.to_string(),
                    provider: params.provider,
                    cover_url: cover_url.map(|url| url.to_string()),
                    bookmarked: known_ids.contains(&id),
                }
            })
            .collect::<Vec<_>>();
        return (StatusCode::OK, Json(results)).into_response();
    }

    // MangaDex cover artwork is intentionally not returned to the browser.
    tokio::time::sleep(provider_delay(&state, Provider::MangaDex).await).await;
    let manga = match mangadex::search(&state.client, query, 32).await {
        Ok(results) => results,
        Err(error) => {
            eprintln!("MangaDex search failed: {error:#}");
            return (StatusCode::BAD_GATEWAY, Json(Vec::<SearchResult>::new())).into_response();
        }
    };
    let known_ids: std::collections::HashSet<String> = state
        .bookmarks
        .lock()
        .await
        .iter()
        .filter(|bookmark| bookmark.provider == Provider::MangaDex)
        .filter_map(|bookmark| provider_series_id(bookmark.provider, &bookmark.url).ok())
        .collect();
    let results = manga
        .into_iter()
        .map(|manga| {
            let url = format!("https://mangadex.org/title/{}", manga.id);
            SearchResult {
                title: manga.title,
                url,
                provider: Provider::MangaDex,
                cover_url: None,
                bookmarked: known_ids.contains(&manga.id.to_ascii_lowercase()),
            }
        })
        .collect::<Vec<_>>();
    (StatusCode::OK, Json(results)).into_response()
}

fn resolve_destination(state: &AppState, path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let target = path.canonicalize().ok()?;
    if !target.is_dir() {
        return None;
    }
    state
        .destination_roots
        .iter()
        .chain(std::iter::once(&state.config.download_dir))
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| target.starts_with(root))
        .then_some(target)
}

async fn get_destinations(State(state): State<AppState>) -> Json<serde_json::Value> {
    let extras = state.extra_destinations.lock().await;
    let mut paths = Vec::new();
    for path in state.destination_roots.iter().chain(extras.iter()) {
        if *path != state.config.download_dir
            && !paths.contains(&path)
            && resolve_destination(&state, path).is_some()
        {
            paths.push(path);
        }
    }
    Json(serde_json::json!({"default": state.config.download_dir, "paths": paths}))
}

fn json_error(status: StatusCode, error: &str) -> axum::response::Response {
    (status, Json(serde_json::json!({"error": error}))).into_response()
}

fn content_type_is(headers: &HeaderMap, allowed: &[&str]) -> bool {
    let Some(value) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let mime = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    allowed.iter().any(|candidate| mime == *candidate)
}

async fn add_destination(
    State(state): State<AppState>,
    Json(input): Json<DestinationInput>,
) -> axum::response::Response {
    if resolve_destination(&state, &input.path).is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Choisissez un dossier existant dans les emplacements de téléchargement autorisés.",
        );
    }
    let mut extras = state.extra_destinations.lock().await;
    if input.path == state.config.download_dir
        || state.destination_roots.contains(&input.path)
        || extras.contains(&input.path)
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    extras.push(input.path);
    if let Err(error) = write_list(
        &state.storage_path.with_file_name("destinations.json"),
        &extras,
    ) {
        extras.pop();
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    StatusCode::CREATED.into_response()
}

async fn is_selectable_destination(state: &AppState, path: Option<&Path>) -> bool {
    let Some(path) = path else { return true };
    resolve_destination(state, path).is_some()
        && (path == state.config.download_dir
            || state.destination_roots.iter().any(|root| root == path)
            || state
                .extra_destinations
                .lock()
                .await
                .iter()
                .any(|extra| extra == path))
}

async fn update_bookmark_destination(
    State(state): State<AppState>,
    AxumPath((provider, id)): AxumPath<(Provider, String)>,
    Json(input): Json<BookmarkDestination>,
) -> axum::response::Response {
    if !is_selectable_destination(&state, input.destination.as_deref()).await {
        return json_error(StatusCode::BAD_REQUEST, "Destination indisponible.");
    }
    let write_guard = state.write_lock.lock().await;
    let (index, previous, snapshot) = {
        let mut bookmarks = state.bookmarks.lock().await;
        let Some(index) = bookmarks.iter().position(|bookmark| {
            bookmark.provider == provider
                && provider_series_id(provider, &bookmark.url).is_ok_and(|value| value == id)
        }) else {
            return json_error(StatusCode::NOT_FOUND, "Manga introuvable.");
        };
        let previous = std::mem::replace(&mut bookmarks[index].destination, input.destination);
        (index, previous, bookmarks.clone())
    };
    if let Err(error) = persist_bookmarks(&state, snapshot).await {
        if let Some(bookmark) = state.bookmarks.lock().await.get_mut(index) {
            bookmark.destination = previous;
        }
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    drop(write_guard);
    StatusCode::NO_CONTENT.into_response()
}

async fn add_bookmark(
    State(state): State<AppState>,
    Json(input): Json<AddBookmark>,
) -> impl IntoResponse {
    let Ok(id) = provider_series_id(input.provider, &input.url) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"URL de manga invalide pour cette source"})),
        )
            .into_response();
    };
    let Ok(url) = Url::parse(&input.url) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"URL invalide"})),
        )
            .into_response();
    };
    let title = input.title.trim();
    if title.is_empty() || title.len() > 300 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"titre invalide"})),
        )
            .into_response();
    }
    let cover_url = input
        .cover_url
        .filter(|raw| validated_cover_url(input.provider, raw).is_some());
    if !is_selectable_destination(&state, input.destination.as_deref()).await {
        return json_error(StatusCode::BAD_REQUEST, "Destination indisponible.");
    }
    let write_guard = state.write_lock.lock().await;
    let (bookmark, previous, snapshot) = {
        let mut bookmarks = state.bookmarks.lock().await;
        if bookmarks.iter().any(|bookmark| {
            bookmark.provider == input.provider
                && provider_series_id(bookmark.provider, &bookmark.url)
                    .ok()
                    .as_deref()
                    == Some(id.as_str())
        }) {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error":"manga déjà suivi"})),
            )
                .into_response();
        }
        let bookmark = Bookmark {
            title: title.to_owned(),
            url: url.to_string(),
            provider: input.provider,
            latest: String::new(),
            latest_id: String::new(),
            latest_downloaded_id: String::new(),
            latest_date: String::new(),
            cover_url,
            destination: input.destination,
        };
        let previous = bookmarks.clone();
        bookmarks.push(bookmark.clone());
        sort_bookmarks(&mut bookmarks);
        (bookmark, previous, bookmarks.clone())
    };
    if let Err(error) = persist_bookmarks(&state, snapshot).await {
        *state.bookmarks.lock().await = previous;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error":error.to_string()})),
        )
            .into_response();
    }
    drop(write_guard);
    (StatusCode::CREATED, Json(bookmark)).into_response()
}

#[derive(Default)]
struct BookmarkMerge {
    imported: usize,
    duplicates: usize,
    invalid: usize,
    total: usize,
}

async fn merge_bookmarks(
    state: &AppState,
    entries: impl IntoIterator<Item = Bookmark>,
) -> Result<BookmarkMerge> {
    let write_guard = state.write_lock.lock().await;
    let (previous, mut report, snapshot) = {
        let mut bookmarks = state.bookmarks.lock().await;
        let previous = bookmarks.clone();
        let mut known = bookmarks
            .iter()
            .filter_map(|bookmark| {
                let id = provider_series_id(bookmark.provider, &bookmark.url).ok()?;
                Some((bookmark.provider, id))
            })
            .collect::<std::collections::HashSet<_>>();
        let mut report = BookmarkMerge::default();
        for mut bookmark in entries {
            let Ok(id) = provider_series_id(bookmark.provider, &bookmark.url) else {
                report.invalid += 1;
                continue;
            };
            let title = bookmark.title.trim();
            if title.is_empty() || title.len() > 500 {
                report.invalid += 1;
                continue;
            }
            if !known.insert((bookmark.provider, id)) {
                report.duplicates += 1;
                continue;
            }
            bookmark.title = title.to_owned();
            migrate_bookmark_markers(&mut bookmark);
            bookmarks.push(bookmark);
            report.imported += 1;
        }
        if report.imported == 0 {
            report.total = bookmarks.len();
            return Ok(report);
        }
        sort_bookmarks(&mut bookmarks);
        (previous, report, bookmarks.clone())
    };
    if let Err(error) = persist_bookmarks(state, snapshot).await {
        *state.bookmarks.lock().await = previous;
        return Err(error);
    }
    drop(write_guard);
    report.total = previous.len() + report.imported;
    Ok(report)
}

async fn import_rustyneko_bookmarks(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> axum::response::Response {
    if !content_type_is(&headers, &["application/json"]) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type application/json requis.",
        );
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let invalid_file = || {
        json_error(
            StatusCode::BAD_REQUEST,
            "Le fichier ne contient pas une liste de favoris RustyNeko valide.",
        )
    };
    let entries: Vec<serde_json::Value> = match serde_json::from_slice(bytes) {
        Ok(entries) => entries,
        Err(_) => return invalid_file(),
    };
    if entries.len() > 10_000 {
        return json_error(StatusCode::BAD_REQUEST, "La liste dépasse 10 000 favoris.");
    }
    let (mut entries, unsupported): (Vec<Bookmark>, _) =
        match decode_saved_series(entries, "/provider") {
            Ok(decoded) => decoded,
            Err(_) => return invalid_file(),
        };
    for bookmark in &mut entries {
        bookmark.cover_url = bookmark
            .cover_url
            .take()
            .filter(|url| validated_cover_url(bookmark.provider, url).is_some());
        if !is_selectable_destination(&state, bookmark.destination.as_deref()).await {
            bookmark.destination = None;
        }
    }
    match merge_bookmarks(&state, entries).await {
        Ok(report) => Json(serde_json::json!({
            "imported": report.imported,
            "duplicates": report.duplicates,
            "unsupported": unsupported + report.invalid,
            "total": report.total,
        }))
        .into_response(),
        Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn import_hakuneko_bookmarks(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> impl IntoResponse {
    if !content_type_is(&headers, &["application/json"]) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type application/json requis.",
        );
    }
    let report = match crate::bookmark_import::parse_hakuneko_bookmarks(&bytes) {
        Ok(report) => report,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response()
        }
    };

    let entries = report.bookmarks.into_iter().map(|item| Bookmark {
        title: item.title,
        url: item.url,
        provider: item.provider,
        ..Bookmark::default()
    });
    match merge_bookmarks(&state, entries).await {
        Ok(result) => Json(serde_json::json!({
            "imported": result.imported,
            "duplicates": report.duplicates + result.duplicates,
            "unsupported": report.unsupported + result.invalid,
            "unsupported_connectors": report.unsupported_connectors,
            "total": result.total,
        }))
        .into_response(),
        Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn import_mihon_tachibk_bookmarks(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> impl IntoResponse {
    if !content_type_is(
        &headers,
        &[
            "application/octet-stream",
            "application/gzip",
            "application/x-gzip",
            "application/x-protobuf",
            "application/protobuf",
        ],
    ) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type binaire (application/octet-stream ou application/gzip) requis.",
        );
    }
    let report = match crate::mihon::parse_tachibk_backup(&bytes) {
        Ok(report) => report,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response();
        }
    };

    let entries = report.bookmarks.into_iter().map(|item| Bookmark {
        title: item.title,
        url: item.url,
        provider: item.provider,
        cover_url: item.cover_url,
        ..Bookmark::default()
    });
    match merge_bookmarks(&state, entries).await {
        Ok(result) => Json(serde_json::json!({
            "imported": result.imported,
            "duplicates": report.duplicates + result.duplicates,
            "unsupported": report.unsupported + result.invalid,
            "unsupported_sources": report.unsupported_sources,
            "total": result.total,
        }))
        .into_response(),
        Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn remove_bookmark(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    remove_bookmark_inner(&state, Provider::WeebCentral, &id).await
}

async fn remove_bookmark_by_provider(
    State(state): State<AppState>,
    AxumPath((provider, id)): AxumPath<(String, String)>,
) -> impl IntoResponse {
    let provider = match provider.as_str() {
        "weebcentral" => Provider::WeebCentral,
        "mangadex" => Provider::MangaDex,
        "mangapill" => Provider::MangaPill,
        "mangadot" => Provider::MangaDot,
        _ => return StatusCode::BAD_REQUEST,
    };
    remove_bookmark_inner(&state, provider, &id).await
}

async fn remove_bookmark_inner(state: &AppState, provider: Provider, id: &str) -> StatusCode {
    let id = if provider == Provider::MangaDex {
        let Ok(id) = normalize_uuid(id) else {
            return StatusCode::BAD_REQUEST;
        };
        id
    } else if !id.is_empty()
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
    {
        id.to_owned()
    } else {
        return StatusCode::BAD_REQUEST;
    };
    let write_guard = state.write_lock.lock().await;
    let (previous, snapshot) = {
        let mut bookmarks = state.bookmarks.lock().await;
        let previous = bookmarks.clone();
        let before = bookmarks.len();
        bookmarks.retain(|bookmark| {
            bookmark.provider != provider
                || provider_series_id(bookmark.provider, &bookmark.url)
                    .ok()
                    .as_deref()
                    != Some(id.as_str())
        });
        if before == bookmarks.len() {
            return StatusCode::NOT_FOUND;
        }
        (previous, bookmarks.clone())
    };
    if let Err(error) = persist_bookmarks(state, snapshot).await {
        *state.bookmarks.lock().await = previous;
        eprintln!("could not save removed bookmark: {error:#}");
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    drop(write_guard);
    StatusCode::NO_CONTENT
}

async fn get_activity(State(state): State<AppState>) -> Json<Vec<ActivityItem>> {
    Json(state.activity.lock().await.clone())
}

fn series_id(raw: &str) -> Result<String> {
    connector::series_id_from_str(raw)
}

fn provider_series_id(provider: Provider, raw: &str) -> Result<String> {
    let url = Url::parse(raw)?;
    let found =
        Provider::from_series_url(raw).ok_or_else(|| anyhow::anyhow!("unsupported manga URL"))?;
    anyhow::ensure!(
        found == provider,
        "URL does not match the selected provider"
    );
    provider
        .series_id_from_url(&url)
        .ok_or_else(|| anyhow::anyhow!("invalid series identifier"))
}

fn normalize_uuid(value: &str) -> Result<String> {
    let url = Url::parse(&format!("https://mangadex.org/title/{value}"))?;
    Provider::MangaDex
        .series_id_from_url(&url)
        .ok_or_else(|| anyhow::anyhow!("invalid UUID"))
}

/// A dashboard request can opt into downloading found chapters for this run.
/// The server setting enables it by default; an explicit `download: false`
/// disables it for this check only, while `download: true` opts in.
#[derive(Deserialize, Default)]
struct CheckRequest {
    #[serde(default)]
    download: Option<bool>,
    bookmark: Option<CheckBookmark>,
}

#[derive(Deserialize)]
struct CheckBookmark {
    provider: Provider,
    id: String,
}

async fn check_bookmarks(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    // Requiring JSON keeps cross-site HTML forms from starting a check.
    if !content_type_is(&headers, &["application/json"]) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type application/json requis.",
        );
    }
    let request = if body.is_empty() {
        CheckRequest::default()
    } else {
        match serde_json::from_slice::<CheckRequest>(&body) {
            Ok(request) => request,
            Err(_) => {
                return json_error(StatusCode::BAD_REQUEST, "Corps JSON invalide.");
            }
        }
    };
    let targeted = request.bookmark.is_some();
    let current = state.bookmarks.lock().await;
    let bookmarks = if let Some(target) = request.bookmark {
        let id = if target.provider == Provider::MangaDex {
            match normalize_uuid(&target.id) {
                Ok(id) => id,
                Err(_) => {
                    return json_error(StatusCode::BAD_REQUEST, "Identifiant MangaDex invalide.")
                }
            }
        } else {
            target.id
        };
        let bookmark = current
            .iter()
            .find(|bookmark| {
                bookmark.provider == target.provider
                    && provider_series_id(bookmark.provider, &bookmark.url)
                        .is_ok_and(|value| value == id)
            })
            .cloned();
        let Some(bookmark) = bookmark else {
            return json_error(StatusCode::NOT_FOUND, "Manga suivi introuvable.");
        };
        vec![bookmark]
    } else {
        current.clone()
    };
    let (lease, snapshot) = begin_check_progress(&state, bookmarks.len(), targeted).await;
    drop(current);
    let Some(lease) = lease else {
        if targeted || snapshot.targeted {
            return json_error(StatusCode::CONFLICT, "Un contrôle est déjà en cours.");
        }
        return (StatusCode::ACCEPTED, Json(snapshot)).into_response();
    };
    tokio::spawn(async move {
        execute_check(&state, request.download, bookmarks, lease).await;
    });
    (StatusCode::ACCEPTED, Json(snapshot)).into_response()
}

/// Claim the slot and publish progress together so callers can tell which
/// kind of check is already running.
async fn begin_check_progress(
    state: &AppState,
    series_total: usize,
    targeted: bool,
) -> (Option<CheckLease>, CheckProgress) {
    let mut progress = state.check_progress.lock().await;
    let lease = state.check_slot.try_acquire();
    if lease.is_none() {
        return (None, progress.clone());
    }
    *progress = CheckProgress {
        check_id: progress.check_id.wrapping_add(1),
        targeted,
        active: true,
        series_checked: 0,
        series_total,
        chapters_checked: 0,
        last_report: None,
    };
    (lease, progress.clone())
}

/// Run one check if the slot is free. Returns `None` when another check (for
/// example the dashboard button) already owns it.
async fn run_check_once(state: &AppState, auto_download: Option<bool>) -> Option<CheckReport> {
    let current = state.bookmarks.lock().await;
    let (lease, _) = begin_check_progress(state, current.len(), false).await;
    let lease = lease?;
    let bookmarks = current.clone();
    drop(current);
    Some(execute_check(state, auto_download, bookmarks, lease).await)
}

/// Run a check that already owns the slot and always publish its final state,
/// including when the worker panics. The lease's `Drop` releases the slot.
async fn execute_check(
    state: &AppState,
    auto_download: Option<bool>,
    bookmarks: Vec<Bookmark>,
    lease: CheckLease,
) -> CheckReport {
    let worker_state = state.clone();
    execute_check_with(state, lease, move || async move {
        perform_check(&worker_state, auto_download, bookmarks).await
    })
    .await
}

/// Worker isolation seam: `tokio::spawn` turns a panic into a `JoinError` so
/// `active` can be cleared and an error report published.
async fn execute_check_with<F, Fut>(state: &AppState, lease: CheckLease, worker: F) -> CheckReport
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = CheckReport> + Send + 'static,
{
    let report = match tokio::spawn(worker()).await {
        Ok(report) => report,
        Err(error) => {
            let detail = if error.is_panic() {
                "check task panicked"
            } else {
                "check task cancelled"
            };
            let mut report = CheckReport::default();
            report.errors.push(format!("{detail}: {error}"));
            report
        }
    };
    {
        let mut progress = state.check_progress.lock().await;
        progress.active = false;
        progress.last_report = Some(report.clone());
        drop(lease);
    }
    report
}

async fn check_progress(State(state): State<AppState>) -> Json<CheckProgress> {
    Json(state.check_progress.lock().await.clone())
}

async fn downloads(State(state): State<AppState>) -> Json<Vec<ActiveDownload>> {
    Json(state.downloads.lock().await.clone())
}

async fn download_history(State(state): State<AppState>) -> Json<Vec<DownloadHistoryItem>> {
    Json(state.download_history.lock().await.clone())
}

/// Inspect the selected bookmarks once. This runs inside the single-flight worker; the
/// caller owns the check lease and the progress bookkeeping.
async fn perform_check(
    state: &AppState,
    auto_download: Option<bool>,
    mut list: Vec<Bookmark>,
) -> CheckReport {
    let configured_auto = state.settings.lock().await.auto_download;
    let auto_download = auto_download.unwrap_or(configured_auto);
    let mut report = CheckReport::default();
    for (index, bookmark) in list.iter_mut().enumerate() {
        if state.shutdown.load(Ordering::Acquire) {
            report.errors.push("shutting down".to_owned());
            break;
        }
        set_activity(
            state,
            &bookmark.title,
            "",
            "checking",
            "Vérification des chapitres",
        )
        .await;
        if index > 0 {
            tokio::time::sleep(provider_delay(state, bookmark.provider).await).await;
        }
        let series_id = match provider_series_id(bookmark.provider, &bookmark.url) {
            Ok(id) => id,
            Err(error) => {
                report.errors.push(format!("{}: {error}", bookmark.title));
                set_activity(state, &bookmark.title, "", "error", error.to_string()).await;
                bump_check_progress(state, index + 1, 0).await;
                continue;
            }
        };
        let chapters = match load_remote_chapters(state, bookmark, &series_id).await {
            Ok(chapters) if !chapters.is_empty() => chapters,
            Ok(_) => {
                report
                    .errors
                    .push(format!("{}: aucun chapitre trouvé", bookmark.title));
                set_activity(state, &bookmark.title, "", "error", "Aucun chapitre trouvé").await;
                bump_check_progress(state, index + 1, 0).await;
                continue;
            }
            Err(error) => {
                report.errors.push(format!("{}: {error}", bookmark.title));
                set_activity(state, &bookmark.title, "", "error", error.to_string()).await;
                bump_check_progress(state, index + 1, 0).await;
                continue;
            }
        };
        bump_check_progress(state, index + 1, chapters.len()).await;
        let newest = &chapters[0];
        if let Some(published_at) = newest.published_at.as_deref() {
            bookmark.latest_date = published_at.to_owned();
        }
        let plan = plan_check(bookmark, &chapters);
        let new_chapters = match plan {
            CheckPlan::Initialized => {
                report.initialized += 1;
                set_activity(
                    state,
                    &bookmark.title,
                    &newest.title,
                    "initialized",
                    "Référence initialisée, historique ignoré",
                )
                .await;
                continue;
            }
            CheckPlan::Unchanged => {
                report.unchanged += 1;
                set_activity(
                    state,
                    &bookmark.title,
                    &newest.title,
                    "up-to-date",
                    "Aucun nouveau chapitre",
                )
                .await;
                continue;
            }
            CheckPlan::Reset => {
                // The marker disappeared from the source; reset to latest but
                // never treat the entire back catalogue as fresh chapters.
                report.errors.push(format!(
                    "{}: chapter marker was unavailable; baseline reset without downloading history",
                    bookmark.title
                ));
                set_activity(
                    state,
                    &bookmark.title,
                    &newest.title,
                    "warning",
                    "Marqueur introuvable, référence réinitialisée sans historique",
                )
                .await;
                continue;
            }
            CheckPlan::Recovered(chapters) => {
                report.errors.push(format!(
                    "{}: download marker unavailable; recovered from the last seen chapter",
                    bookmark.title
                ));
                set_activity(
                    state,
                    &bookmark.title,
                    &newest.title,
                    "warning",
                    "Marqueur de téléchargement introuvable, reprise depuis le dernier chapitre vu",
                )
                .await;
                chapters
            }
            CheckPlan::NewChapters(chapters) => chapters,
        };
        let latest_was_newest = bookmark.latest_id == newest.id;
        let downloaded_before = report.downloaded;
        let mut completed = true;
        if auto_download {
            let target_dir = if let Some(path) = &bookmark.destination {
                let Some(root) = resolve_destination(state, path) else {
                    report.errors.push(format!(
                        "{} : destination indisponible ({})",
                        bookmark.title,
                        path.display()
                    ));
                    // The chapter was still seen; only the download marker stays
                    // behind so the next check retries from here.
                    record_check_outcome(bookmark, newest, auto_download, false);
                    set_activity(
                        state,
                        &bookmark.title,
                        &newest.title,
                        "retry",
                        "Destination indisponible : le prochain contrôle réessaiera",
                    )
                    .await;
                    continue;
                };
                root
            } else {
                state.config.download_dir.clone()
            };
            for chapter in &new_chapters {
                let already_downloaded = {
                    let download_dir = target_dir.clone();
                    let provider_id = bookmark.provider.id();
                    let series_id = series_id.clone();
                    let series_title = bookmark.title.clone();
                    let chapter_title = chapter.title.clone();
                    let chapter_id = chapter.id.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::archive::has_downloaded_chapter(
                            &download_dir,
                            provider_id,
                            &series_id,
                            &series_title,
                            &chapter_title,
                            &chapter_id,
                        )
                    })
                    .await
                    .unwrap_or(false)
                };
                if already_downloaded {
                    set_activity(
                        state,
                        &bookmark.title,
                        &chapter.title,
                        "already-downloaded",
                        "Chapitre déjà disponible localement",
                    )
                    .await;
                    continue;
                }
                set_activity(
                    state,
                    &bookmark.title,
                    &chapter.title,
                    "downloading",
                    "Téléchargement en cours",
                )
                .await;
                match download_chapter(
                    state,
                    &target_dir,
                    chapter,
                    bookmark.provider,
                    &bookmark.title,
                )
                .await
                {
                    Ok(()) => {
                        report.downloaded += 1;
                        set_activity(
                            state,
                            &bookmark.title,
                            &chapter.title,
                            "downloaded",
                            "Chapitre téléchargé",
                        )
                        .await;
                    }
                    Err(error) => {
                        report
                            .errors
                            .push(format!("{} · {}: {error}", bookmark.title, chapter.title));
                        set_activity(
                            state,
                            &bookmark.title,
                            &chapter.title,
                            "error",
                            error.to_string(),
                        )
                        .await;
                        completed = false;
                        break;
                    }
                }
            }
        }
        record_check_outcome(bookmark, newest, auto_download, completed);
        if completed {
            if latest_was_newest && report.downloaded == downloaded_before {
                // Only the download marker was behind (auto-download was off):
                // nothing new was seen and nothing was fetched this run.
                report.unchanged += 1;
                set_activity(
                    state,
                    &bookmark.title,
                    &newest.title,
                    "up-to-date",
                    "Aucun nouveau chapitre",
                )
                .await;
            } else {
                report.updated += 1;
                set_activity(
                    state,
                    &bookmark.title,
                    &newest.title,
                    "updated",
                    format!("{} nouveau(x) chapitre(s)", new_chapters.len()),
                )
                .await;
            }
        } else {
            set_activity(
                state,
                &bookmark.title,
                &newest.title,
                "retry",
                "Échec partiel : le prochain contrôle réessaiera",
            )
            .await;
        }
    }
    let write_guard = state.write_lock.lock().await;
    let snapshot = {
        let mut current = state.bookmarks.lock().await;
        for updated in &list {
            if let Some(target) = current.iter_mut().find(|bookmark| {
                bookmark.provider == updated.provider && bookmark.url == updated.url
            }) {
                target.latest_id = updated.latest_id.clone();
                target.latest_downloaded_id = updated.latest_downloaded_id.clone();
                target.latest = updated.latest.clone();
                target.latest_date = updated.latest_date.clone();
            }
        }
        current.clone()
    };
    if let Err(error) = persist_bookmarks(state, snapshot).await {
        // Keep the in-memory markers: the next check must not lose the
        // chapters it just saw, even when the disk write failed.
        report
            .errors
            .push(format!("could not save bookmarks: {error}"));
    }
    drop(write_guard);
    report
}

/// What a check should do with one bookmark after listing its chapters.
enum CheckPlan {
    /// First run: both markers were seeded to the newest chapter.
    Initialized,
    /// Both the last-seen and last-downloaded markers already point at the top.
    Unchanged,
    /// The previous marker vanished from the source and was reset safely.
    Reset,
    /// The download marker vanished but the seen marker is still present:
    /// recover from the seen marker instead of losing newer chapters.
    Recovered(Vec<RemoteChapter>),
    /// Chapters between the download marker and the newest one, oldest first.
    NewChapters(Vec<RemoteChapter>),
}

/// Compare the bookmarks' markers with the remote chapter list without doing
/// any network or disk work. `chapters` must be newest-first and non-empty.
fn plan_check(bookmark: &mut Bookmark, chapters: &[RemoteChapter]) -> CheckPlan {
    let newest = &chapters[0];
    bookmark.latest_id = bookmark.provider.chapter_marker(&bookmark.latest_id);
    bookmark.latest_downloaded_id = bookmark
        .provider
        .chapter_marker(&bookmark.latest_downloaded_id);
    if bookmark.latest_id.is_empty() {
        // First successful listing: ignore the whole back catalogue, including
        // when auto-download is enabled later.
        bookmark.latest_id = newest.id.clone();
        bookmark.latest_downloaded_id = newest.id.clone();
        bookmark.latest = newest.title.clone();
        return CheckPlan::Initialized;
    }
    if bookmark.latest_downloaded_id.is_empty() {
        // Legacy bookmark that predates the download marker: the last seen
        // chapter is the safe baseline.
        bookmark.latest_downloaded_id = bookmark.latest_id.clone();
    }
    if bookmark.latest_id == newest.id && bookmark.latest_downloaded_id == newest.id {
        return CheckPlan::Unchanged;
    }
    let Some(old_index) = chapters
        .iter()
        .position(|chapter| chapter.id == bookmark.latest_downloaded_id)
    else {
        // The download marker disappeared. If the last seen chapter is still
        // available, use it as the recovery point so chapters newer than it
        // are not lost. The older pending gap is unrecoverable, but reported.
        if let Some(seen_index) = chapters
            .iter()
            .position(|chapter| chapter.id == bookmark.latest_id)
        {
            bookmark.latest_downloaded_id = bookmark.latest_id.clone();
            let mut recovered = chapters[..seen_index].to_vec();
            recovered.reverse();
            return CheckPlan::Recovered(recovered);
        }
        bookmark.latest_id = newest.id.clone();
        bookmark.latest_downloaded_id = newest.id.clone();
        bookmark.latest = newest.title.clone();
        return CheckPlan::Reset;
    };
    let mut new_chapters = chapters[..old_index].to_vec();
    new_chapters.reverse(); // oldest first, preserving reading order
    CheckPlan::NewChapters(new_chapters)
}

/// `latest_id` always follows the newest chapter (seen). The download marker
/// only moves once every pending chapter was handled successfully and downloads
/// were enabled for this run.
fn record_check_outcome(
    bookmark: &mut Bookmark,
    newest: &RemoteChapter,
    auto_download: bool,
    completed: bool,
) {
    bookmark.latest_id = newest.id.clone();
    bookmark.latest = newest.title.clone();
    if auto_download && completed {
        bookmark.latest_downloaded_id = newest.id.clone();
    }
}

async fn load_remote_chapters(
    state: &AppState,
    bookmark: &Bookmark,
    series_id: &str,
) -> Result<Vec<RemoteChapter>> {
    // Only the chapter listing shares the global request gate. Chapter page
    // downloads pace themselves and must not block searches or cover fetches
    // for the whole duration of a check.
    let _gate = state.request_gate.lock().await;
    match bookmark.provider {
        Provider::WeebCentral => {
            let series_url = Url::parse(&bookmark.url)?;
            let list_url = series_url.join(&format!("/series/{series_id}/full-chapter-list"))?;
            let response = state
                .client
                .get(list_url.clone())
                .header(header::REFERER, bookmark.url.as_str())
                .header("hx-request", "true")
                .header("hx-current-url", bookmark.url.as_str())
                .send()
                .await?
                .error_for_status()?;
            let body = response.text().await?;
            connector::parse_chapters(&body, &list_url).map(|chapters| {
                chapters
                    .into_iter()
                    .map(|chapter| RemoteChapter {
                        id: chapter.id,
                        title: chapter.title,
                        url: Some(chapter.url),
                        mangadex: None,
                        published_at: chapter.published_at,
                    })
                    .collect()
            })
        }
        Provider::MangaDex => {
            let mangadex_language = {
                let settings = state.settings.lock().await;
                settings.mangadex_language_opt().map(str::to_owned)
            };
            let chapters =
                mangadex::list_chapters(&state.client, series_id, mangadex_language.as_deref())
                    .await?;
            Ok(chapters
                .into_iter()
                .map(|chapter| {
                    let published_at = chapter.published_at.clone();
                    RemoteChapter {
                        id: chapter.id.clone(),
                        title: chapter.display_title(),
                        url: None,
                        mangadex: Some(chapter),
                        published_at,
                    }
                })
                .collect())
        }
        Provider::MangaPill => {
            let chapters = crate::mangapill::list_chapters(&state.client, &bookmark.url).await?;
            Ok(chapters
                .into_iter()
                .map(|chapter| RemoteChapter {
                    id: chapter.id,
                    title: chapter.title,
                    url: Some(chapter.url),
                    mangadex: None,
                    published_at: None,
                })
                .collect())
        }
        Provider::MangaDot => {
            let chapters = mangadot::list_chapters(&state.client, &bookmark.url).await?;
            Ok(chapters
                .into_iter()
                .map(|chapter| RemoteChapter {
                    id: chapter.id,
                    title: chapter.title,
                    url: Some(chapter.url),
                    mangadex: None,
                    published_at: chapter.added_at,
                })
                .collect())
        }
    }
}

fn chapter_directory(
    download_dir: &Path,
    series_title: &str,
    chapter_title: &str,
    chapter_id: &str,
) -> PathBuf {
    crate::archive::chapter_output_directory(download_dir, series_title, chapter_title, chapter_id)
}

async fn set_activity(
    state: &AppState,
    series: &str,
    chapter: &str,
    status: &str,
    detail: impl Into<String>,
) {
    let updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let snapshot = {
        let mut activity = state.activity.lock().await;
        activity.insert(
            0,
            ActivityItem {
                series: series.to_owned(),
                chapter: chapter.to_owned(),
                state: status.to_owned(),
                detail: detail.into(),
                updated_at,
            },
        );
        activity.truncate(80);
        activity.clone()
    };
    if state
        .storage_path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        let path = state.storage_path.with_file_name("activity.json");
        let _ = tokio::task::spawn_blocking(move || write_json(&path, &snapshot)).await;
    }
}

fn is_disallowed_download_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

/// Chapter pages must be plain HTTPS images on the public internet. This blocks
/// obvious SSRF targets and non-TLS downgrades even when a source page is hostile.
fn validate_remote_fetch_url(url: &Url) -> Result<()> {
    anyhow::ensure!(
        url.scheme() == "https",
        "refusing non-HTTPS download URL: {url}"
    );
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "refusing download URL with credentials: {url}"
    );
    let host = url.host_str().context("download URL missing host")?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        anyhow::ensure!(
            !is_disallowed_download_ip(ip),
            "refusing private or local download host: {host}"
        );
        return Ok(());
    }
    let lower = host.to_ascii_lowercase();
    anyhow::ensure!(
        !(lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local")),
        "refusing local download host: {host}"
    );
    Ok(())
}

async fn fetch_page_bytes(
    state: &AppState,
    url: &Url,
    referer: &str,
    provider: Provider,
    index: usize,
) -> Result<(Vec<u8>, &'static str)> {
    validate_remote_fetch_url(url)?;
    let mut response = state
        .client
        .get(url.clone())
        .header(header::REFERER, referer)
        .send()
        .await?
        .error_for_status()?;
    validate_remote_fetch_url(response.url())?;
    if let Some(length) = response.content_length() {
        anyhow::ensure!(
            length <= MAX_PAGE_DOWNLOAD_BYTES,
            "{} page {} is too large ({} bytes)",
            provider.label(),
            index + 1,
            length
        );
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    anyhow::ensure!(
        !content_type.starts_with("text/html"),
        "{} returned HTML at page {} (possible site challenge)",
        provider.label(),
        index + 1
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            (bytes.len() as u64).saturating_add(chunk.len() as u64) <= MAX_PAGE_DOWNLOAD_BYTES,
            "{} page {} exceeds the {} MiB limit",
            provider.label(),
            index + 1,
            MAX_PAGE_DOWNLOAD_BYTES / (1024 * 1024)
        );
        bytes.extend_from_slice(&chunk);
    }
    anyhow::ensure!(
        !bytes.is_empty(),
        "empty {} page {}",
        provider.label(),
        index + 1
    );
    let extension = connector::image_extension_from_content(response.url(), &content_type, &bytes)
        .with_context(|| format!("could not determine {} image format", provider.label()))?;
    Ok((bytes, extension))
}

async fn download_chapter(
    state: &AppState,
    target_dir: &Path,
    chapter: &RemoteChapter,
    provider: Provider,
    series_title: &str,
) -> Result<()> {
    begin_download(state, series_title, &chapter.title, provider).await;
    let result = download_chapter_inner(state, target_dir, chapter, provider, series_title).await;
    let history_snapshot = match &result {
        Ok(info) => {
            Some(push_download_history(state, series_title, &chapter.title, provider, info).await)
        }
        Err(_) => None,
    };
    finish_download(state, series_title, &chapter.title).await;
    if let Some(snapshot) = history_snapshot {
        persist_download_history(state, snapshot).await;
    }
    result.map(|_| ())
}

struct FinalizeDownload<'a> {
    export_cbz: bool,
    chapter_dir: &'a Path,
    final_directory: PathBuf,
    series_title: &'a str,
    chapter: &'a RemoteChapter,
    pages: usize,
    total_bytes: u64,
}

async fn finalize_chapter_download(params: FinalizeDownload<'_>) -> Result<CompletedDownloadInfo> {
    if params.export_cbz {
        let archive_path = crate::archive::chapter_archive_path(&params.final_directory);
        let cbz_dir = params.chapter_dir.to_path_buf();
        let cbz_target = archive_path.clone();
        let series_title = params.series_title.to_owned();
        let chapter_title = params.chapter.title.clone();
        let metadata_owned = params.chapter.mangadex.as_ref().map(|chapter| {
            (
                chapter.volume.clone(),
                chapter.chapter_number.clone(),
                chapter.scanlation_group_name.clone(),
                chapter.translated_language.clone(),
            )
        });
        let size_bytes = tokio::task::spawn_blocking(move || -> Result<u64> {
            crate::archive::publish_cbz(&cbz_dir, &cbz_target, |target| {
                if let Some((volume, number, translator, language)) = &metadata_owned {
                    let metadata = crate::archive::ComicMetadata {
                        volume: volume.as_deref(),
                        number: number.as_deref(),
                        translator: translator.as_deref(),
                        language: Some(language),
                    };
                    crate::archive::create_cbz_from_dir_with_metadata(
                        &cbz_dir,
                        target,
                        &series_title,
                        &chapter_title,
                        Some(&metadata),
                    )
                } else {
                    crate::archive::create_cbz_from_dir(
                        &cbz_dir,
                        target,
                        &series_title,
                        &chapter_title,
                    )
                }
            })?;
            Ok(fs::metadata(&cbz_target)
                .map(|meta| meta.len())
                .unwrap_or(0))
        })
        .await
        .context("join CBZ publication task")??;
        return Ok(CompletedDownloadInfo {
            output_path: archive_path,
            pages: params.pages,
            size_bytes,
        });
    }
    tokio::fs::write(params.chapter_dir.join(".complete"), b"ok").await?;
    let _ = tokio::fs::remove_file(params.chapter_dir.join(".in-progress")).await;
    Ok(CompletedDownloadInfo {
        output_path: params.final_directory,
        pages: params.pages,
        size_bytes: params.total_bytes,
    })
}

async fn download_chapter_inner(
    state: &AppState,
    target_dir: &Path,
    chapter: &RemoteChapter,
    provider: Provider,
    series_title: &str,
) -> Result<CompletedDownloadInfo> {
    if provider == Provider::MangaDex {
        return download_mangadex_chapter(state, target_dir, chapter, series_title).await;
    }
    if provider == Provider::MangaPill {
        return download_mangapill_chapter(state, target_dir, chapter, series_title).await;
    }
    if provider == Provider::MangaDot {
        return download_mangadot_chapter(state, target_dir, chapter, series_title).await;
    }
    let chapter_url = chapter
        .url
        .as_ref()
        .context("WeebCentral chapter URL missing")?;
    tokio::time::sleep(provider_delay(state, provider).await).await;
    let mut images_url = chapter_url.clone();
    images_url
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid chapter URL"))?
        .pop_if_empty()
        .push("images");
    images_url.set_query(Some(
        "is_prev=False&current_page=1&reading_style=long_strip",
    ));
    let response = state
        .client
        .get(images_url)
        .header(header::REFERER, chapter_url.as_str())
        .header("hx-request", "true")
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;
    let image_urls = connector::parse_image_urls(&body, chapter_url)?;
    anyhow::ensure!(
        image_urls.len() <= MAX_PAGES_PER_CHAPTER,
        "{} chapter has too many pages ({})",
        provider.label(),
        image_urls.len()
    );

    let export_cbz = state.settings.lock().await.export_cbz;
    let final_directory = chapter_directory(target_dir, series_title, &chapter.title, &chapter.id);
    let staging = staging_tempdir_for(export_cbz, &state.config.staging_dir)?;
    let chapter_dir = staging
        .as_ref()
        .map(|directory| directory.path().to_owned())
        .unwrap_or_else(|| final_directory.clone());
    fs::create_dir_all(&chapter_dir)
        .with_context(|| format!("create {}", chapter_dir.display()))?;
    if !export_cbz {
        let _ = tokio::fs::remove_file(chapter_dir.join(".complete")).await;
    }
    tokio::fs::write(chapter_dir.join(".in-progress"), b"downloading").await?;
    let mut total_bytes: u64 = 0;
    for (index, image_url) in image_urls.iter().enumerate() {
        if state.shutdown.load(Ordering::Acquire) {
            bail!("shutting down");
        }
        tokio::time::sleep(provider_delay(state, provider).await).await;
        let (bytes, extension) =
            fetch_page_bytes(state, image_url, chapter_url.as_str(), provider, index).await?;
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        let page_path = chapter_dir.join(format!("{:03}.{extension}", index + 1));
        tokio::fs::write(&page_path, &bytes)
            .await
            .with_context(|| format!("write {}", page_path.display()))?;
        update_download_progress(
            state,
            series_title,
            &chapter.title,
            index + 1,
            image_urls.len(),
        )
        .await;
    }
    finalize_chapter_download(FinalizeDownload {
        export_cbz,
        chapter_dir: &chapter_dir,
        final_directory,
        series_title,
        chapter,
        pages: image_urls.len(),
        total_bytes,
    })
    .await
}

async fn download_mangapill_chapter(
    state: &AppState,
    target_dir: &Path,
    remote: &RemoteChapter,
    series_title: &str,
) -> Result<CompletedDownloadInfo> {
    let chapter_url = remote
        .url
        .as_ref()
        .context("MangaPill chapter URL missing")?;
    tokio::time::sleep(provider_delay(state, Provider::MangaPill).await).await;
    let page_urls = crate::mangapill::page_urls(&state.client, chapter_url.as_str()).await?;
    anyhow::ensure!(
        !page_urls.is_empty(),
        "MangaPill chapter has no page images"
    );
    download_resolved_pages(
        state,
        target_dir,
        remote,
        series_title,
        &page_urls,
        chapter_url,
        Provider::MangaPill,
    )
    .await
}

async fn download_mangadot_chapter(
    state: &AppState,
    target_dir: &Path,
    remote: &RemoteChapter,
    series_title: &str,
) -> Result<CompletedDownloadInfo> {
    let chapter_url = remote
        .url
        .as_ref()
        .context("MangaDot chapter URL missing")?;
    tokio::time::sleep(provider_delay(state, Provider::MangaDot).await).await;
    let page_urls = mangadot::page_urls(&state.client, chapter_url.as_str()).await?;
    anyhow::ensure!(!page_urls.is_empty(), "MangaDot chapter has no page images");
    download_resolved_pages(
        state,
        target_dir,
        remote,
        series_title,
        &page_urls,
        chapter_url,
        Provider::MangaDot,
    )
    .await
}

async fn download_resolved_pages(
    state: &AppState,
    target_dir: &Path,
    remote: &RemoteChapter,
    series_title: &str,
    page_urls: &[Url],
    referer: &Url,
    provider: Provider,
) -> Result<CompletedDownloadInfo> {
    anyhow::ensure!(
        page_urls.len() <= MAX_PAGES_PER_CHAPTER,
        "{} chapter has too many pages ({})",
        provider.label(),
        page_urls.len()
    );
    let export_cbz = state.settings.lock().await.export_cbz;
    let final_directory = chapter_directory(target_dir, series_title, &remote.title, &remote.id);
    let staging = staging_tempdir_for(export_cbz, &state.config.staging_dir)?;
    let chapter_dir = staging
        .as_ref()
        .map(|directory| directory.path().to_owned())
        .unwrap_or_else(|| final_directory.clone());
    fs::create_dir_all(&chapter_dir)
        .with_context(|| format!("create {}", chapter_dir.display()))?;
    if !export_cbz {
        let _ = tokio::fs::remove_file(chapter_dir.join(".complete")).await;
    }
    tokio::fs::write(chapter_dir.join(".in-progress"), b"downloading").await?;
    let delay = provider_delay(state, provider).await;
    let mut total_bytes: u64 = 0;
    for (index, page_url) in page_urls.iter().enumerate() {
        if state.shutdown.load(Ordering::Acquire) {
            bail!("shutting down");
        }
        tokio::time::sleep(delay).await;
        let (bytes, extension) =
            fetch_page_bytes(state, page_url, referer.as_str(), provider, index).await?;
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        let page_path = chapter_dir.join(format!("{:03}.{extension}", index + 1));
        tokio::fs::write(&page_path, &bytes)
            .await
            .with_context(|| format!("write {}", page_path.display()))?;
        update_download_progress(
            state,
            series_title,
            &remote.title,
            index + 1,
            page_urls.len(),
        )
        .await;
    }

    finalize_chapter_download(FinalizeDownload {
        export_cbz,
        chapter_dir: &chapter_dir,
        final_directory,
        series_title,
        chapter: remote,
        pages: page_urls.len(),
        total_bytes,
    })
    .await
}

/// Per-connector pacing, mirroring the desktop defaults and safety floors.
async fn provider_delay(state: &AppState, provider: Provider) -> Duration {
    Duration::from_millis(state.settings.lock().await.delay_for(provider))
}

async fn download_mangadex_chapter(
    state: &AppState,
    target_dir: &Path,
    remote: &RemoteChapter,
    series_title: &str,
) -> Result<CompletedDownloadInfo> {
    let chapter = remote
        .mangadex
        .as_ref()
        .context("MangaDex chapter metadata missing")?;
    tokio::time::sleep(provider_delay(state, Provider::MangaDex).await).await;
    let pages = mangadex::chapter_pages(&state.client, &chapter.id).await?;
    anyhow::ensure!(!pages.is_empty(), "MangaDex chapter has no pages");
    anyhow::ensure!(
        pages.len() <= MAX_PAGES_PER_CHAPTER,
        "MangaDex chapter has too many pages ({})",
        pages.len()
    );
    let export_cbz = state.settings.lock().await.export_cbz;
    let final_directory = chapter_directory(target_dir, series_title, &remote.title, &chapter.id);
    let staging = staging_tempdir_for(export_cbz, &state.config.staging_dir)?;
    let chapter_dir = staging
        .as_ref()
        .map(|directory| directory.path().to_owned())
        .unwrap_or_else(|| final_directory.clone());
    fs::create_dir_all(&chapter_dir)
        .with_context(|| format!("create {}", chapter_dir.display()))?;
    if !export_cbz {
        let _ = tokio::fs::remove_file(chapter_dir.join(".complete")).await;
    }
    tokio::fs::write(chapter_dir.join(".in-progress"), b"downloading").await?;
    let mut total_bytes: u64 = 0;
    for (index, page_url) in pages.iter().enumerate() {
        if state.shutdown.load(Ordering::Acquire) {
            bail!("shutting down");
        }
        tokio::time::sleep(provider_delay(state, Provider::MangaDex).await).await;
        let (bytes, extension) = fetch_page_bytes(
            state,
            page_url,
            "https://mangadex.org/",
            Provider::MangaDex,
            index,
        )
        .await?;
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        tokio::fs::write(
            chapter_dir.join(format!("{:03}.{extension}", index + 1)),
            &bytes,
        )
        .await
        .with_context(|| format!("write MangaDex page {}", index + 1))?;
        update_download_progress(state, series_title, &remote.title, index + 1, pages.len()).await;
    }
    finalize_chapter_download(FinalizeDownload {
        export_cbz,
        chapter_dir: &chapter_dir,
        final_directory,
        series_title,
        chapter: remote,
        pages: pages.len(),
        total_bytes,
    })
    .await
}

fn env_u64(name: &str, default: u64) -> u64 {
    env_u64_opt(name).unwrap_or(default)
}
fn env_u64_opt(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}
fn env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<bool>().ok())
        .unwrap_or(default)
}

fn bookmarks_path() -> PathBuf {
    if let Some(path) = std::env::var_os("RUSTYNEKO_DATA_DIR") {
        return PathBuf::from(path).join("bookmarks.json");
    }
    crate::storage::data_root().join("bookmarks.json")
}

fn read_bookmarks(path: &Path) -> Result<Vec<Bookmark>> {
    let entries = read_list(path)?;
    let (mut bookmarks, _) = decode_saved_series(entries, "/provider")
        .with_context(|| format!("parse {}", path.display()))?;
    for bookmark in &mut bookmarks {
        migrate_bookmark_markers(bookmark);
    }
    sort_bookmarks(&mut bookmarks);
    Ok(bookmarks)
}

/// Case-insensitive natural title order, matching the desktop favorites list
/// and the order users expect when a new series is added.
fn sort_bookmarks(bookmarks: &mut [Bookmark]) {
    bookmarks.sort_by(|left, right| {
        natural_cmp(&left.title.to_lowercase(), &right.title.to_lowercase())
            .then_with(|| natural_cmp(&left.title, &right.title))
    });
}

/// Older bookmarks only stored the last chapter seen. Treat it as already
/// downloaded so enabling auto-download later never grabs the whole backlog.
fn migrate_bookmark_markers(bookmark: &mut Bookmark) {
    if bookmark.latest_downloaded_id.is_empty() {
        bookmark.latest_downloaded_id = bookmark.provider.chapter_marker(&bookmark.latest_id);
    }
}

fn read_list<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    Ok(read_json(path)?.unwrap_or_default())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("parse {}", path.display()))
}

fn write_bookmarks(path: &Path, bookmarks: &[Bookmark]) -> Result<()> {
    write_list(path, bookmarks)
}

/// Persist a bookmark snapshot on a blocking thread. Callers hold
/// `state.write_lock`, which serializes mutations with the write without
/// blocking readers of `state.bookmarks`.
async fn persist_bookmarks(state: &AppState, snapshot: Vec<Bookmark>) -> Result<()> {
    let path = state.storage_path.clone();
    tokio::task::spawn_blocking(move || write_bookmarks(&path, &snapshot))
        .await
        .context("join bookmark write task")?
}

fn write_list<T: Serialize>(path: &Path, items: &[T]) -> Result<()> {
    write_json(path, items)
}

fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let parent = containing_directory(path);
    fs::create_dir_all(parent)?;
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create temporary file in {}", parent.display()))?;
    temporary
        .write_all(&bytes)
        .with_context(|| format!("write temporary file for {}", path.display()))?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[derive(Clone, Serialize)]
struct LibrarySeries {
    series: String,
    chapters: Vec<LibraryChapter>,
}

#[derive(Clone, Serialize)]
struct LibraryChapter {
    file: String,
    title: String,
    size_bytes: u64,
}

#[derive(Deserialize)]
struct LibraryChapterQuery {
    series: String,
    chapter: String,
}

#[derive(Deserialize)]
struct LibraryPageQuery {
    series: String,
    chapter: String,
    page: usize,
}

#[derive(Serialize)]
struct LibraryPagesResponse {
    series: String,
    chapter: String,
    page_count: usize,
    pages: Vec<String>,
}

async fn list_library(State(state): State<AppState>) -> Json<Vec<LibrarySeries>> {
    let root = state.config.download_dir.clone();
    let result = tokio::task::spawn_blocking(move || scan_cbz_library(&root))
        .await
        .unwrap_or_default();
    Json(result)
}

async fn library_cbz_pages(
    State(state): State<AppState>,
    Query(query): Query<LibraryChapterQuery>,
) -> impl IntoResponse {
    let path = match resolve_cbz_path(&state.config.download_dir, &query.series, &query.chapter) {
        Ok(path) => path,
        Err(status) => return status.into_response(),
    };
    let series = query.series;
    let chapter = query.chapter;
    match tokio::task::spawn_blocking(move || list_cbz_image_names(&path)).await {
        Ok(Ok(pages)) => (
            StatusCode::OK,
            Json(LibraryPagesResponse {
                series,
                chapter,
                page_count: pages.len(),
                pages,
            }),
        )
            .into_response(),
        Ok(Err(_)) | Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn library_cbz_page(
    State(state): State<AppState>,
    Query(query): Query<LibraryPageQuery>,
) -> impl IntoResponse {
    let path = match resolve_cbz_path(&state.config.download_dir, &query.series, &query.chapter) {
        Ok(path) => path,
        Err(status) => return status.into_response(),
    };
    let page_index = query.page;
    match tokio::task::spawn_blocking(move || read_cbz_page_bytes(&path, page_index)).await {
        Ok(Ok(Some((mime, bytes)))) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, max-age=300"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(_)) | Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

fn resolve_cbz_path(
    download_dir: &std::path::Path,
    series: &str,
    chapter: &str,
) -> std::result::Result<PathBuf, StatusCode> {
    if !is_safe_segment(series) || !is_safe_segment(chapter) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let is_cbz = std::path::Path::new(chapter)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cbz"));
    if !is_cbz {
        return Err(StatusCode::BAD_REQUEST);
    }
    let canonical_root = download_dir
        .canonicalize()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let path = download_dir.join(series).join(chapter);
    let canonical_path = path.canonicalize().map_err(|_| StatusCode::NOT_FOUND)?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if !canonical_path.is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(canonical_path)
}

fn scan_cbz_library(root: &std::path::Path) -> Vec<LibrarySeries> {
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    // Dashboards refresh the library often. Keep the directory walk warm for a
    // few seconds instead of rescanning and stat-ing every file per request.
    type LibraryCache = Mutex<Option<(PathBuf, Instant, Vec<LibrarySeries>)>>;
    static CACHE: OnceLock<LibraryCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_root, fetched_at, series)) = guard.as_ref() {
            if cached_root == root && fetched_at.elapsed() < std::time::Duration::from_secs(5) {
                return series.clone();
            }
        }
    }

    let series = scan_cbz_library_uncached(root);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((root.to_path_buf(), Instant::now(), series.clone()));
    }
    series
}

fn scan_cbz_library_uncached(root: &std::path::Path) -> Vec<LibrarySeries> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut series_list = Vec::new();
    for entry in entries.flatten() {
        let series_path = entry.path();
        if !series_path.is_dir() {
            continue;
        }
        let Some(series_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(chapter_entries) = fs::read_dir(&series_path) else {
            continue;
        };
        let mut chapters = Vec::new();
        for chapter_entry in chapter_entries.flatten() {
            let chapter_path = chapter_entry.path();
            if !chapter_path.is_file() {
                continue;
            }
            let is_cbz = chapter_path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cbz"));
            if !is_cbz {
                continue;
            }
            let Some(file) = chapter_entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let title = chapter_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&file)
                .to_owned();
            let size_bytes = chapter_entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            chapters.push(LibraryChapter {
                file,
                title,
                size_bytes,
            });
        }
        if !chapters.is_empty() {
            chapters.sort_by(|left, right| natural_cmp(&left.title, &right.title));
            series_list.push(LibrarySeries {
                series: series_name,
                chapters,
            });
        }
    }
    series_list.sort_by(|left, right| {
        left.series
            .to_ascii_lowercase()
            .cmp(&right.series.to_ascii_lowercase())
    });
    series_list
}

fn list_cbz_image_names(path: &std::path::Path) -> Result<Vec<String>> {
    type CacheEntry = (PathBuf, u64, Option<std::time::SystemTime>, Vec<String>);
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CacheEntry>>> =
        std::sync::OnceLock::new();

    let meta = fs::metadata(path).ok();
    let key = meta.as_ref().map(|m| (m.len(), m.modified().ok()));
    if let Some((len, modified)) = key {
        let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let guard = cache.lock().unwrap();
        if let Some(entry) = guard
            .iter()
            .find(|entry| entry.0 == path && entry.1 == len && entry.2 == modified)
        {
            return Ok(entry.3.clone());
        }
    }

    let file = fs::File::open(path)?;
    let archive = zip::ZipArchive::new(file)?;
    let mut pages = archive
        .file_names()
        .filter_map(|name| name.ok())
        .filter(|name| {
            !name.ends_with('/') && crate::archive::is_image(std::path::Path::new(name.as_ref()))
        })
        .map(|name| name.into_owned())
        .collect::<Vec<_>>();
    pages.sort_by(|left, right| natural_cmp(left, right));

    if let Some((len, modified)) = key {
        let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        let mut guard = cache.lock().unwrap();
        guard.retain(|entry| entry.0 != path);
        if guard.len() >= 32 {
            guard.remove(0);
        }
        guard.push((path.to_path_buf(), len, modified, pages.clone()));
    }
    Ok(pages)
}

fn read_cbz_page_bytes(
    path: &std::path::Path,
    page_index: usize,
) -> Result<Option<(&'static str, Vec<u8>)>> {
    let pages = list_cbz_image_names(path)?;
    let Some(name) = pages.get(page_index) else {
        return Ok(None);
    };
    let file = fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let entry = archive.by_name(name)?;
    const MAX_PAGE_BYTES: u64 = 64 * 1024 * 1024;
    let mut bytes = Vec::new();
    entry.take(MAX_PAGE_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_PAGE_BYTES, "page too large");
    // Browsers mostly cannot display JPEG XL, so library pages in that format
    // are converted before they leave the server.
    if crate::media::page_needs_transcode(std::path::Path::new(name)) {
        let (transcoded, _) = crate::media::transcode_page(&bytes).map_err(anyhow::Error::msg)?;
        return Ok(Some((crate::media::TRANSCODED_MIME, transcoded)));
    }
    Ok(Some((image_mime_type(name), bytes)))
}

fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let mut a = left.as_bytes();
    let mut b = right.as_bytes();
    while !a.is_empty() && !b.is_empty() {
        if a[0].is_ascii_digit() && b[0].is_ascii_digit() {
            let a_len = a.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let b_len = b.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let a_num = &a[..a_len];
            let b_num = &b[..b_len];
            let a_trimmed = match a_num.iter().position(|&byte| byte != b'0') {
                Some(idx) => &a_num[idx..],
                None => &a_num[a_num.len()..],
            };
            let b_trimmed = match b_num.iter().position(|&byte| byte != b'0') {
                Some(idx) => &b_num[idx..],
                None => &b_num[b_num.len()..],
            };
            let cmp = a_trimmed
                .len()
                .cmp(&b_trimmed.len())
                .then_with(|| a_trimmed.cmp(b_trimmed))
                .then_with(|| a_num.len().cmp(&b_num.len()));
            if cmp != std::cmp::Ordering::Equal {
                return cmp;
            }
            a = &a[a_len..];
            b = &b[b_len..];
        } else {
            let cmp = a[0].to_ascii_lowercase().cmp(&b[0].to_ascii_lowercase());
            if cmp != std::cmp::Ordering::Equal {
                return cmp;
            }
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

fn image_mime_type(name: &str) -> &'static str {
    match std::path::Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("avif") => "image/avif",
        Some("jxl") => "image/jxl",
        Some("bmp") => "image/bmp",
        Some("tiff") => "image/tiff",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod library_reader_tests {
    use super::*;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    #[test]
    fn cover_cache_is_provider_scoped_and_rejects_untrusted_urls() {
        assert!(validated_cover_url(
            Provider::WeebCentral,
            "https://temp.compsci88.com/covers/example.jpg"
        )
        .is_some());
        assert!(validated_cover_url(
            Provider::WeebCentral,
            "https://example.org/covers/example.jpg"
        )
        .is_none());
        assert!(validated_cover_url(
            Provider::WeebCentral,
            "http://temp.compsci88.com/covers/example.jpg"
        )
        .is_none());
        assert!(validated_cover_url(
            Provider::MangaDex,
            "https://temp.compsci88.com/covers/example.jpg"
        )
        .is_none());

        let url = "https://temp.compsci88.com/covers/example.jpg";
        let path = cover_cache_path(
            std::path::Path::new("/data/bookmarks.json"),
            Provider::WeebCentral,
            "../../series/42",
            url,
        );
        assert_eq!(
            path,
            std::path::Path::new(&format!(
                "/data/covers/weebcentral-______series_42-{:016x}.webp",
                fnv1a_64(url.as_bytes())
            ))
        );
    }

    #[test]
    fn cover_cache_path_is_keyed_by_the_cover_url() {
        let first = cover_cache_path(
            std::path::Path::new("/data/bookmarks.json"),
            Provider::WeebCentral,
            "01TEST",
            "https://temp.compsci88.com/covers/first.jpg",
        );
        let second = cover_cache_path(
            std::path::Path::new("/data/bookmarks.json"),
            Provider::WeebCentral,
            "01TEST",
            "https://temp.compsci88.com/covers/second.jpg",
        );
        assert_ne!(first, second);
    }

    #[test]
    fn cached_covers_are_resized_and_webp_encoded() {
        use std::io::Cursor;

        let source_image =
            image::RgbaImage::from_pixel(900, 1200, image::Rgba([90, 120, 180, 255]));
        let mut source = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(source_image)
            .write_to(&mut source, image::ImageFormat::Png)
            .unwrap();
        let encoded = encode_cover_webp(source.get_ref()).unwrap();
        assert_eq!(
            image::guess_format(&encoded).unwrap(),
            image::ImageFormat::WebP
        );
        let decoded = image::load_from_memory(&encoded).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (360, 480));
    }

    #[test]
    fn web_dashboard_stays_focused_on_downloads_and_administration() {
        assert!(HTML.contains("id=\"page-library\""));
        assert!(HTML.contains("id=\"page-admin\""));
        assert!(HTML.contains("Ajouter un manga"));
        assert!(HTML.contains("Activité récente"));
        assert!(!HTML.contains("page-reader"));
        assert!(!HTML.contains("Lecteur CBZ"));
    }

    #[test]
    fn dashboard_renders_version_and_build_date() {
        let page = rendered_index();
        assert!(page.contains("RustyNeko v"));
        assert!(page.contains(env!("CARGO_PKG_VERSION")));
        assert!(!page.contains("__RUSTYNEKO_VERSION__"));
        assert!(!page.contains("__RUSTYNEKO_BUILD_DATE__"));
    }

    #[test]
    fn provider_selection_accepts_mangadot() {
        let mangadot: SearchQuery =
            serde_json::from_str(r#"{"q":"one piece","provider":"mangadot"}"#).unwrap();
        assert_eq!(mangadot.provider, Provider::MangaDot);
    }

    #[tokio::test]
    async fn provider_delays_match_the_desktop_defaults() {
        let mut state = super::auth_tests::test_state(None);
        state.config.request_delay = Duration::ZERO;
        state.config.connector_delays = ConnectorDelays::default();
        *state.settings.lock().await = RuntimeSettings::from_config(&state.config);
        assert_eq!(
            provider_delay(&state, Provider::WeebCentral).await,
            Duration::from_millis(2_500)
        );
        assert_eq!(
            provider_delay(&state, Provider::MangaDex).await,
            Duration::from_millis(1_600)
        );
        assert_eq!(
            provider_delay(&state, Provider::MangaPill).await,
            Duration::from_millis(1_200)
        );
    }

    #[test]
    fn resolve_cbz_path_rejects_traversal_and_non_cbz() {
        let temp = tempfile::tempdir().unwrap();
        let series_dir = temp.path().join("GALAXIAS");
        fs::create_dir_all(&series_dir).unwrap();
        let cbz_path = series_dir.join("Chapter 1.cbz");
        fs::write(&cbz_path, b"dummy").unwrap();

        assert_eq!(
            resolve_cbz_path(temp.path(), "../etc", "Chapter 1.cbz").unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            resolve_cbz_path(temp.path(), "GALAXIAS", "..\\secret.cbz").unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            resolve_cbz_path(temp.path(), "GALAXIAS", "Chapter 1.txt").unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            resolve_cbz_path(temp.path(), "GALAXIAS", "Missing.cbz").unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            resolve_cbz_path(temp.path(), "GALAXIAS", "Chapter 1.cbz").unwrap(),
            cbz_path.canonicalize().unwrap()
        );

        let outside = tempfile::tempdir().unwrap();
        let outside_cbz = outside.path().join("Secret.cbz");
        fs::write(&outside_cbz, b"secret").unwrap();
        let symlink_path = series_dir.join("Symlink.cbz");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_cbz, &symlink_path).unwrap();
            assert_eq!(
                resolve_cbz_path(temp.path(), "GALAXIAS", "Symlink.cbz").unwrap_err(),
                StatusCode::BAD_REQUEST
            );
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(&outside_cbz, &symlink_path).is_ok() {
                assert_eq!(
                    resolve_cbz_path(temp.path(), "GALAXIAS", "Symlink.cbz").unwrap_err(),
                    StatusCode::BAD_REQUEST
                );
            }
        }
    }

    #[test]
    fn scans_library_and_reads_sorted_cbz_pages() {
        let temp = tempfile::tempdir().unwrap();
        let cbz_path = temp.path().join("GALAXIAS").join("Chapter 1.cbz");
        fs::create_dir_all(cbz_path.parent().unwrap()).unwrap();
        {
            let file = fs::File::create(&cbz_path).unwrap();
            let mut writer = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file("002.png", options).unwrap();
            writer.write_all(b"page-two").unwrap();
            writer.start_file("001.jpg", options).unwrap();
            writer.write_all(b"page-one").unwrap();
            writer.start_file("ComicInfo.xml", options).unwrap();
            writer.write_all(b"<ComicInfo/>").unwrap();
            writer.finish().unwrap();
        }

        let library = scan_cbz_library(temp.path());
        assert_eq!(library.len(), 1);
        assert_eq!(library[0].series, "GALAXIAS");
        assert_eq!(library[0].chapters[0].file, "Chapter 1.cbz");

        let pages = list_cbz_image_names(&cbz_path).unwrap();
        assert_eq!(pages, vec!["001.jpg", "002.png"]);

        let (mime, bytes) = read_cbz_page_bytes(&cbz_path, 1).unwrap().unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"page-two");
        assert!(read_cbz_page_bytes(&cbz_path, 2).unwrap().is_none());
    }

    #[test]
    fn natural_sorting_orders_chapters_and_pages_numerically() {
        let temp = tempfile::tempdir().unwrap();
        let series_dir = temp.path().join("GALAXIAS");
        fs::create_dir_all(&series_dir).unwrap();

        for name in ["Chapter 10.cbz", "Chapter 2.cbz", "Chapter 1.cbz"] {
            let path = series_dir.join(name);
            let file = fs::File::create(&path).unwrap();
            let mut writer = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for page in ["10.jpg", "2.jpg", "1.jpg"] {
                writer.start_file(page, options).unwrap();
                writer.write_all(b"img").unwrap();
            }
            writer.finish().unwrap();
        }

        let library = scan_cbz_library(temp.path());
        let titles = library[0]
            .chapters
            .iter()
            .map(|ch| ch.title.as_str())
            .collect::<Vec<_>>();
        assert_eq!(titles, vec!["Chapter 1", "Chapter 2", "Chapter 10"]);

        let pages = list_cbz_image_names(&series_dir.join("Chapter 1.cbz")).unwrap();
        assert_eq!(pages, vec!["1.jpg", "2.jpg", "10.jpg"]);
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    pub(super) fn test_state(auth_token: Option<&str>) -> AppState {
        AppState {
            client: Client::new(),
            cover_client: Client::new(),
            bookmarks: Arc::new(Mutex::new(Vec::new())),
            write_lock: Arc::new(Mutex::new(())),
            storage_path: PathBuf::from("bookmarks.json"),
            poll_interval: Arc::new(Mutex::new(watch::channel(0).0)),
            destination_roots: Arc::new(Vec::new()),
            extra_destinations: Arc::new(Mutex::new(Vec::new())),
            config: HeadlessConfig {
                poll_interval: Duration::ZERO,
                auto_download: false,
                download_dir: PathBuf::new(),
                staging_dir: PathBuf::new(),
                export_cbz: true,
                request_delay: Duration::from_millis(900),
                connector_delays: ConnectorDelays::default(),
                mangadex_language: Some("en".to_owned()),
                log_enabled: false,
                auth_token: auth_token.map(str::to_owned),
                allowed_hosts: Vec::new(),
                cookie_secure: false,
            },
            request_gate: Arc::new(Mutex::new(())),
            settings: Arc::new(Mutex::new(RuntimeSettings::default())),
            activity: Arc::new(Mutex::new(Vec::new())),
            check_progress: Arc::new(Mutex::new(CheckProgress::default())),
            check_slot: CheckSlot::default(),
            downloads: Arc::new(Mutex::new(Vec::new())),
            download_history: Arc::new(Mutex::new(Vec::new())),
            next_check_at: Arc::new(Mutex::new(None)),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    fn router(auth_token: Option<&str>) -> Router {
        let state = test_state(auth_token);
        let auth = ApiAuth::new(state.config.auth_token.clone(), state.config.cookie_secure);
        build_router(state, auth)
    }

    async fn status(app: Router, request: Request<Body>) -> StatusCode {
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn updates_to_the_check_interval_are_persisted_and_sent_to_the_scheduler() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        let mut schedule = state.poll_interval.lock().await.subscribe();
        let app = build_router(state.clone(), ApiAuth::default());
        let update = |seconds: u64| {
            Request::put("/api/settings/scheduler")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"poll_interval_seconds": seconds}).to_string(),
                ))
                .unwrap()
        };
        assert_eq!(status(app.clone(), update(21_600)).await, StatusCode::OK);
        assert!(schedule.has_changed().unwrap());
        assert_eq!(*schedule.borrow_and_update(), 21_600);
        assert_eq!(
            status(app.clone(), update(1)).await,
            StatusCode::BAD_REQUEST
        );
        assert!(!schedule.has_changed().unwrap());
        assert_eq!(status(app, update(0)).await, StatusCode::OK);
        assert_eq!(*schedule.borrow_and_update(), 0);

        let saved: SchedulerSettings = read_json(&directory.path().join("scheduler.json"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.poll_interval_seconds, 0);
    }

    #[tokio::test]
    async fn native_bookmark_import_preserves_markers_and_keeps_existing_entries() {
        let temporary = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = temporary.path().join("bookmarks.json");
        let library = temporary.path().join("library");
        fs::create_dir(&library).unwrap();
        state.config.download_dir = library.clone();
        state.destination_roots = Arc::new(vec![library.clone()]);
        let router = build_router(state.clone(), ApiAuth::default());
        let entries = serde_json::json!([
            {
                "title": "Berserk",
                "url": "https://mangadex.org/title/801513ba-a712-498c-8f57-cae55b38cc92",
                "provider": "mangadex",
                "latest": "Chapter 100",
                "latest_id": "chapter-marker",
                "destination": library
            },
            {
                "title": "Local cover",
                "url": "https://weebcentral.com/series/01TEST/Local-Cover",
                "cover_url": "C:/users/cover.webp",
                "destination": temporary.path()
            },
            {
                "title": "Invalid",
                "url": "https://example.com/series/123"
            },
            {
                "title": "From a retired connector",
                "url": "https://example.org/series/456",
                "provider": "retired"
            }
        ]);
        fs::write(&state.storage_path, entries.to_string()).unwrap();
        let saved = read_bookmarks(&state.storage_path).unwrap();
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[0].latest_id, "chapter-marker");
        fs::remove_file(&state.storage_path).unwrap();

        let request = |body: String| {
            Request::post("/api/bookmarks/import-rustyneko")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let response = router
            .clone()
            .oneshot(request(entries.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(report["unsupported"], 2);
        let saved = read_bookmarks(&state.storage_path).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].latest_id, "chapter-marker");
        assert_eq!(saved[0].destination.as_ref(), Some(&library));
        assert!(saved[1].cover_url.is_none());
        assert!(saved[1].destination.is_none());

        let mut duplicate = entries[0].clone();
        duplicate["latest_id"] = serde_json::json!("different-marker");
        assert_eq!(
            status(router, request(serde_json::json!([duplicate]).to_string())).await,
            StatusCode::OK
        );
        let saved = read_bookmarks(&state.storage_path).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].latest_id, "chapter-marker");
    }

    #[tokio::test]
    async fn destinations_persist_and_can_be_changed_on_existing_bookmarks() {
        let temporary = tempfile::tempdir().unwrap();
        let default = temporary.path().join("downloads");
        let extra = default.join("French");
        let outside = temporary.path().join("outside");
        fs::create_dir_all(&extra).unwrap();
        fs::create_dir(&outside).unwrap();
        let mut state = test_state(None);
        state.config.download_dir = default;
        state.storage_path = temporary.path().join("bookmarks.json");
        assert!(resolve_destination(&state, &outside).is_none());
        let app = build_router(state.clone(), ApiAuth::default());
        let send = |uri: &str, method: &str, json: serde_json::Value| {
            Request::builder()
                .uri(uri)
                .method(method)
                .header("content-type", "application/json")
                .body(Body::from(json.to_string()))
                .unwrap()
        };
        let id = "801513ba-a712-498c-8f57-cae55b38cc92";
        let endpoint = format!("/api/bookmarks/mangadex/{id}/destination");
        assert_eq!(
            status(
                app.clone(),
                send(
                    "/api/destinations",
                    "POST",
                    serde_json::json!({"path": outside})
                )
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(
                app.clone(),
                send(
                    "/api/destinations",
                    "POST",
                    serde_json::json!({"path": extra})
                )
            )
            .await,
            StatusCode::CREATED
        );
        assert_eq!(
            status(
                app.clone(),
                send(
                    "/api/bookmarks",
                    "POST",
                    serde_json::json!({
                        "title": "Berserk", "url": format!("https://mangadex.org/title/{id}"),
                        "provider": "mangadex", "destination": extra
                    })
                )
            )
            .await,
            StatusCode::CREATED
        );
        assert_eq!(
            read_bookmarks(&state.storage_path).unwrap()[0]
                .destination
                .as_ref(),
            Some(&extra)
        );
        assert_eq!(
            read_list::<PathBuf>(&state.storage_path.with_file_name("destinations.json")).unwrap(),
            vec![extra]
        );
        assert_eq!(
            status(
                app,
                send(&endpoint, "PUT", serde_json::json!({"destination": null}))
            )
            .await,
            StatusCode::NO_CONTENT
        );
        assert!(read_bookmarks(&state.storage_path).unwrap()[0]
            .destination
            .is_none());
    }

    #[tokio::test]
    async fn download_registry_tracks_pages_and_clears_finished_jobs() {
        let state = test_state(None);
        begin_download(&state, "Series", "Chapter 1", Provider::WeebCentral).await;
        update_download_progress(&state, "Series", "Chapter 1", 2, 5).await;
        let jobs = state.downloads.lock().await.clone();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].series, "Series");
        assert_eq!(jobs[0].chapter, "Chapter 1");
        assert_eq!(jobs[0].provider, "weebcentral");
        assert_eq!(jobs[0].pages_done, 2);
        assert_eq!(jobs[0].pages_total, 5);
        finish_download(&state, "Series", "Chapter 1").await;
        assert!(state.downloads.lock().await.is_empty());
    }

    #[tokio::test]
    async fn async_check_returns_accepted_and_records_final_report() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = dir.path().join("bookmarks.json");
        let auth = ApiAuth::new(state.config.auth_token.clone(), false);
        let app = build_router(state, auth);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/check")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(r#"{"download":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let started: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(started["active"], true);

        let mut finished = None;
        for _ in 0..40 {
            let poll = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("GET")
                        .uri("/api/check/progress")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(poll.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(poll.into_body(), 64 * 1024)
                .await
                .unwrap();
            let progress: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if progress["active"] == false {
                finished = Some(progress);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let finished = finished.expect("background check should finish");
        assert!(finished["last_report"].is_object());
        assert_eq!(finished["last_report"]["updated"], 0);
        assert_eq!(finished["last_report"]["unchanged"], 0);
    }

    #[tokio::test]
    async fn manual_bookmark_check_only_visits_the_selected_provider_and_id() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        // Close the local connection during the source request so the test
        // can observe the selected entry without contacting a live connector.
        tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
        state.client = Client::builder()
            .no_proxy()
            .resolve("weebcentral.com", local)
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        state.bookmarks.lock().await.extend([
            Bookmark {
                title: "Refresh this manga".to_owned(),
                url: format!(
                    "https://weebcentral.com:{}/series/123/Selected",
                    local.port()
                ),
                ..Bookmark::default()
            },
            Bookmark {
                title: "Leave this manga alone".to_owned(),
                url: "https://mangadot.to/manga/123".to_owned(),
                provider: Provider::MangaDot,
                ..Bookmark::default()
            },
        ]);
        let app = build_router(state.clone(), ApiAuth::new(None, false));
        let request = |body: &'static str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/check")
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body))
                .unwrap()
        };
        let response = app
            .clone()
            .oneshot(request(
                r#"{"bookmark":{"provider":"weebcentral","id":"456"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let target = r#"{"download":false,"bookmark":{"provider":"weebcentral","id":"123"}}"#;
        let (lease, _) = begin_check_progress(&state, 2, false).await;
        let response = app.clone().oneshot(request(target)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        drop(lease);

        let response = app.oneshot(request(target)).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let started: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(started["series_total"], 1);
        assert_eq!(started["active"], true);
        let finished = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let progress = state.check_progress.lock().await.clone();
                if !progress.active {
                    break progress;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(finished.series_checked, 1);
        let report = finished.last_report.unwrap();
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].starts_with("Refresh this manga:"));
        assert!(state
            .activity
            .lock()
            .await
            .iter()
            .all(|item| item.series == "Refresh this manga"));
    }

    #[test]
    fn token_comparison_is_exact_and_constant_time_shaped() {
        let auth = ApiAuth::new(Some("  s3cret  ".to_owned()), false);
        assert!(auth.required());
        assert!(auth.matches("s3cret"));
        assert!(!auth.matches("s3cres"));
        assert!(!auth.matches("s3cret "));
        assert!(!auth.matches(""));
        assert!(!ApiAuth::new(None, false).required());
        assert!(!ApiAuth::new(Some("   ".to_owned()), false).required());
    }

    #[tokio::test]
    async fn requests_are_open_when_no_token_is_configured() {
        let app = router(None);
        let response = app
            .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_or_wrong_token_is_rejected() {
        assert_eq!(
            status(
                router(Some("s3cret")),
                Request::get("/api/health").body(Body::empty()).unwrap()
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(
                router(Some("s3cret")),
                Request::get("/api/health")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(
                router(Some("s3cret")),
                Request::get("/").body(Body::empty()).unwrap()
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn accepted_tokens_unlock_the_api() {
        for request in [
            Request::get("/api/health")
                .header(header::AUTHORIZATION, "Bearer s3cret")
                .body(Body::empty())
                .unwrap(),
            Request::get("/api/health")
                .header(AUTH_HEADER, "s3cret")
                .body(Body::empty())
                .unwrap(),
            Request::get("/api/health")
                .header(header::COOKIE, "other=1; rustyneko_token=s3cret")
                .body(Body::empty())
                .unwrap(),
        ] {
            assert_eq!(
                status(router(Some("s3cret")), request).await,
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn query_token_is_traded_for_a_cookie_and_stripped() {
        let response = router(Some("s3cret"))
            .oneshot(
                Request::get("/api/library?token=s3cret&page=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/api/library?page=2"
        );
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cookie.starts_with("rustyneko_token=s3cret;"));
        assert!(cookie.contains("HttpOnly"));
    }

    #[test]
    fn query_token_helper_filters_only_the_token_pair() {
        fn parse(uri: &str) -> Option<(String, String)> {
            let request = Request::get(uri).body(Body::empty()).unwrap();
            query_token(&request)
        }
        assert_eq!(
            parse("/?token=abc"),
            Some(("abc".to_owned(), "/".to_owned()))
        );
        assert_eq!(
            parse("/x?token=abc&q=1"),
            Some(("abc".to_owned(), "/x?q=1".to_owned()))
        );
        assert_eq!(parse("/x?q=1"), None);
        assert_eq!(parse("/x"), None);
        assert_eq!(parse("/x?token="), None);
    }

    #[test]
    fn host_allowlist_accepts_loopback_and_configured_hosts() {
        let allowed = vec!["dashboard.example.com".to_owned()];
        assert!(host_is_allowed("127.0.0.1:8765", &allowed));
        assert!(host_is_allowed("localhost", &allowed));
        assert!(host_is_allowed("[::1]:8765", &allowed));
        assert!(host_is_allowed("dashboard.example.com:443", &allowed));
        assert!(!host_is_allowed("evil.example", &allowed));
        assert!(!host_is_allowed("127.0.0.1.evil.example", &allowed));
        assert!(!host_is_allowed("", &allowed));
    }

    #[tokio::test]
    async fn foreign_hosts_are_rejected() {
        assert_eq!(
            status(
                router(None),
                Request::get("/api/health")
                    .header(header::HOST, "evil.example")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::MISDIRECTED_REQUEST
        );
        assert_eq!(
            status(
                router(None),
                Request::get("/api/health")
                    .header(header::HOST, "127.0.0.1:8765")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn healthz_stays_public() {
        assert_eq!(
            status(
                router(Some("correct-token")),
                Request::get("/healthz").body(Body::empty()).unwrap()
            )
            .await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn dashboard_sets_security_headers() {
        let response = router(None)
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        for name in [
            "content-security-policy",
            "x-frame-options",
            "referrer-policy",
            "x-content-type-options",
            "permissions-policy",
        ] {
            assert!(headers.contains_key(name), "missing {name}");
        }
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }

    #[tokio::test]
    async fn dashboard_is_gzip_encoded_when_requested() {
        let response = router(None)
            .oneshot(
                Request::get("/")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        let json = router(None)
            .oneshot(
                Request::get("/api/health")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json.status(), StatusCode::OK);
        assert_eq!(
            json.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
    }

    #[tokio::test]
    async fn mutating_routes_require_json_content_type() {
        let app = router(None);
        assert_eq!(
            status(
                app.clone(),
                Request::post("/api/check")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("x=1"))
                    .unwrap()
            )
            .await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            status(
                app.clone(),
                Request::post("/api/bookmarks/import-rustyneko")
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from("[]"))
                    .unwrap()
            )
            .await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            status(
                app.clone(),
                Request::post("/api/check")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("sec-fetch-site", "cross-site")
                    .body(Body::from("{}"))
                    .unwrap()
            )
            .await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(
                app,
                Request::post("/api/check")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap()
            )
            .await,
            StatusCode::ACCEPTED
        );
    }

    #[tokio::test]
    async fn authentication_failures_are_throttled() {
        let app = router(Some("correct-token"));
        for _ in 0..AUTH_FAILURE_LIMIT {
            assert_eq!(
                status(
                    app.clone(),
                    Request::get("/api/health").body(Body::empty()).unwrap()
                )
                .await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            status(
                app.clone(),
                Request::get("/api/health").body(Body::empty()).unwrap()
            )
            .await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status(
                app,
                Request::get("/api/health")
                    .header(AUTH_HEADER, "correct-token")
                    .body(Body::empty())
                    .unwrap()
            )
            .await,
            StatusCode::OK
        );
    }

    #[test]
    fn remote_download_urls_reject_private_hosts_and_plain_http() {
        for raw in [
            "http://example.com/page.jpg",
            "https://127.0.0.1/page.jpg",
            "https://192.168.1.10/page.jpg",
            "https://[::1]/page.jpg",
            "https://localhost/page.jpg",
            "https://user:pass@example.com/page.jpg",
        ] {
            assert!(
                validate_remote_fetch_url(&Url::parse(raw).unwrap()).is_err(),
                "{raw} should be rejected"
            );
        }
        assert!(
            validate_remote_fetch_url(&Url::parse("https://example.com/page.jpg").unwrap()).is_ok()
        );
    }

    #[test]
    fn auth_token_validation_rejects_unsafe_tokens() {
        let loopback = SocketAddr::from(([127, 0, 0, 1], 8765));
        let public = SocketAddr::from(([0, 0, 0, 0], 8765));
        assert!(validate_auth_config(Some("short"), loopback).is_ok());
        assert!(validate_auth_config(Some("   "), loopback).is_err());
        assert!(validate_auth_config(Some("bad token;with cold"), loopback).is_err());
        assert!(validate_auth_config(Some("short"), public).is_ok());
        assert!(validate_auth_config(Some("0123456789abcdef0123456789abcdef"), public).is_ok());
    }

    fn remote_chapter(id: &str) -> RemoteChapter {
        RemoteChapter {
            id: id.to_owned(),
            title: format!("Chapter {id}"),
            url: None,
            mangadex: None,
            published_at: None,
        }
    }

    fn bookmark_with_markers(latest_id: &str, latest_downloaded_id: &str) -> Bookmark {
        Bookmark {
            title: "Series".to_owned(),
            url: "https://weebcentral.com/series/01TEST/Series".to_owned(),
            provider: Provider::WeebCentral,
            latest: String::new(),
            latest_id: latest_id.to_owned(),
            latest_downloaded_id: latest_downloaded_id.to_owned(),
            latest_date: String::new(),
            cover_url: None,
            destination: None,
        }
    }

    #[test]
    fn check_slot_allows_only_one_lease() {
        let slot = CheckSlot::default();
        let first = slot.try_acquire().expect("first lease should win");
        assert!(slot.try_acquire().is_none(), "second lease must be refused");
        drop(first);
        assert!(slot.try_acquire().is_some(), "slot must be reusable");
    }

    #[tokio::test]
    async fn concurrent_checks_run_only_once_and_release_the_slot() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        let held = state.check_slot.try_acquire().unwrap();
        assert!(
            run_check_once(&state, None).await.is_none(),
            "a running check must make further checks no-ops"
        );
        assert!(run_check_once(&state, None).await.is_none());
        drop(held);

        let report = run_check_once(&state, None)
            .await
            .expect("the slot is free again");
        assert!(report.errors.is_empty());
        let progress = state.check_progress.lock().await.clone();
        assert!(!progress.active);
        assert!(progress.last_report.is_some());
    }

    #[tokio::test]
    async fn scheduler_skips_while_a_manual_check_owns_the_slot() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        let (manual, snapshot) = begin_check_progress(&state, 0, false).await;
        let manual = manual.unwrap();
        assert!(snapshot.active);

        assert!(
            run_check_once(&state, None).await.is_none(),
            "the scheduler must not start a second check"
        );
        let progress = state.check_progress.lock().await.clone();
        assert!(progress.active, "the manual check is still running");
        assert_eq!(progress.series_checked, 0);
        drop(manual);
    }

    fn panic_on_purpose() -> CheckReport {
        panic!("simulated check panic");
    }

    #[tokio::test]
    async fn panicking_check_clears_active_and_releases_the_slot() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        let (lease, _) = begin_check_progress(&state, 0, false).await;
        let lease = lease.unwrap();

        let report = execute_check_with(&state, lease, || async { panic_on_purpose() }).await;
        assert!(
            report.errors.iter().any(|error| error.contains("panic")),
            "a panic must be reported: {:?}",
            report.errors
        );
        let progress = state.check_progress.lock().await.clone();
        assert!(!progress.active, "active must be reset after a panic");
        assert!(progress.last_report.is_some());
        assert!(
            state.check_slot.try_acquire().is_some(),
            "the lease must be released after a panic"
        );
    }

    #[test]
    fn auto_download_off_advances_seen_but_not_downloaded() {
        let chapters = vec![
            remote_chapter("c3"),
            remote_chapter("c2"),
            remote_chapter("c1"),
        ];
        let mut bookmark = bookmark_with_markers("c1", "c1");
        let CheckPlan::NewChapters(gap) = plan_check(&mut bookmark, &chapters) else {
            panic!("a gap was expected");
        };
        assert_eq!(gap.len(), 2);
        record_check_outcome(&mut bookmark, &chapters[0], false, true);
        assert_eq!(bookmark.latest_id, "c3");
        assert_eq!(
            bookmark.latest_downloaded_id, "c1",
            "seen advances while the download marker stays put"
        );
    }

    #[test]
    fn enabling_auto_download_catches_up_the_seen_gap() {
        let chapters = vec![
            remote_chapter("c3"),
            remote_chapter("c2"),
            remote_chapter("c1"),
        ];
        let mut bookmark = bookmark_with_markers("c1", "c1");
        assert!(matches!(
            plan_check(&mut bookmark, &chapters),
            CheckPlan::NewChapters(_)
        ));
        record_check_outcome(&mut bookmark, &chapters[0], false, true);
        assert_eq!(bookmark.latest_id, "c3");
        assert_eq!(bookmark.latest_downloaded_id, "c1");

        let CheckPlan::NewChapters(gap) = plan_check(&mut bookmark, &chapters) else {
            panic!("enabling downloads must expose the gap");
        };
        assert_eq!(
            gap.iter()
                .map(|chapter| chapter.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c2", "c3"]
        );
        record_check_outcome(&mut bookmark, &chapters[0], true, true);
        assert_eq!(bookmark.latest_id, "c3");
        assert_eq!(bookmark.latest_downloaded_id, "c3");
    }

    #[test]
    fn partial_download_failure_keeps_the_resume_marker() {
        let chapters = vec![
            remote_chapter("c3"),
            remote_chapter("c2"),
            remote_chapter("c1"),
        ];
        let mut bookmark = bookmark_with_markers("c1", "c1");
        let CheckPlan::NewChapters(_) = plan_check(&mut bookmark, &chapters) else {
            panic!("a gap was expected");
        };
        record_check_outcome(&mut bookmark, &chapters[0], true, false);
        assert_eq!(bookmark.latest_id, "c3");
        assert_eq!(bookmark.latest_downloaded_id, "c1");

        let CheckPlan::NewChapters(retry) = plan_check(&mut bookmark, &chapters) else {
            panic!("a failed download must be retried");
        };
        assert_eq!(retry.len(), 2);
    }

    #[test]
    fn missing_download_marker_resets_without_downloading_history() {
        let chapters = vec![
            remote_chapter("c3"),
            remote_chapter("c2"),
            remote_chapter("c1"),
        ];
        let mut bookmark = bookmark_with_markers("gone", "gone");
        assert!(matches!(
            plan_check(&mut bookmark, &chapters),
            CheckPlan::Reset
        ));
        assert_eq!(bookmark.latest_id, "c3");
        assert_eq!(bookmark.latest_downloaded_id, "c3");
    }

    #[test]
    fn missing_download_marker_recovers_from_the_seen_marker() {
        let chapters = vec![
            remote_chapter("c4"),
            remote_chapter("c3"),
            remote_chapter("c2"),
            remote_chapter("c1"),
        ];
        let mut bookmark = bookmark_with_markers("c2", "gone");
        let CheckPlan::Recovered(gap) = plan_check(&mut bookmark, &chapters) else {
            panic!("the seen marker should be used as the recovery point");
        };
        assert_eq!(
            gap.iter()
                .map(|chapter| chapter.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c3", "c4"]
        );
        assert_eq!(bookmark.latest_downloaded_id, "c2");
    }

    #[test]
    fn first_check_seeds_both_markers_to_ignore_history() {
        let chapters = vec![remote_chapter("c3"), remote_chapter("c2")];
        let mut bookmark = bookmark_with_markers("", "");
        assert!(matches!(
            plan_check(&mut bookmark, &chapters),
            CheckPlan::Initialized
        ));
        assert_eq!(bookmark.latest_id, "c3");
        assert_eq!(bookmark.latest_downloaded_id, "c3");

        let later = vec![
            remote_chapter("c4"),
            chapters[0].clone(),
            chapters[1].clone(),
        ];
        let CheckPlan::NewChapters(gap) = plan_check(&mut bookmark, &later) else {
            panic!("only the new chapter should be pending");
        };
        assert_eq!(gap.len(), 1);
        assert_eq!(gap[0].id, "c4");
    }

    #[test]
    fn bookmark_list_is_loaded_in_case_insensitive_title_order() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bookmarks.json");
        fs::write(
            &path,
            serde_json::json!([
                {"title": "Zom 100", "url": "https://weebcentral.com/series/01TEST/Zom-100", "provider": "weebcentral"},
                {"title": "Berserk", "url": "https://weebcentral.com/series/01TEST/Berserk", "provider": "weebcentral"},
                {"title": "after God", "url": "https://weebcentral.com/series/01TEST/After-God", "provider": "weebcentral"}
            ])
            .to_string(),
        )
        .unwrap();

        let saved = read_bookmarks(&path).unwrap();
        assert_eq!(
            saved
                .iter()
                .map(|bookmark| bookmark.title.as_str())
                .collect::<Vec<_>>(),
            vec!["after God", "Berserk", "Zom 100"]
        );
    }

    #[test]
    fn legacy_bookmarks_migrate_the_download_marker_on_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bookmarks.json");
        fs::write(
            &path,
            serde_json::json!([{
                "title": "Series",
                "url": "https://weebcentral.com/series/01TEST/Series",
                "provider": "weebcentral",
                "latest": "Chapter 5",
                "latest_id": "c5"
            }])
            .to_string(),
        )
        .unwrap();
        let saved = read_bookmarks(&path).unwrap();
        assert_eq!(saved[0].latest_downloaded_id, "c5");

        let legacy: Bookmark = serde_json::from_str(
            r#"{"title":"Series","url":"https://weebcentral.com/series/01TEST/Series","latest_id":"c5"}"#,
        )
        .unwrap();
        assert_eq!(legacy.latest_downloaded_id, "");

        let serialized = serde_json::to_value(Bookmark::default()).unwrap();
        assert!(
            serialized.get("latest_downloaded_id").is_none(),
            "an empty marker must stay out of the JSON for compatibility"
        );
    }

    #[test]
    fn poll_interval_validation_matches_the_api_contract() {
        assert!(validate_poll_seconds(0).is_ok());
        assert!(validate_poll_seconds(59).is_err());
        assert!(validate_poll_seconds(60).is_ok());
        assert!(validate_poll_seconds(MAX_POLL_INTERVAL_SECONDS).is_ok());
        assert!(validate_poll_seconds(MAX_POLL_INTERVAL_SECONDS + 1).is_err());
    }

    #[test]
    fn poll_interval_from_env_rejects_less_than_a_minute() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::env::var_os("RUSTYNEKO_POLL_SECONDS");
        std::env::set_var("RUSTYNEKO_POLL_SECONDS", "1");
        assert!(HeadlessConfig::from_env().is_err());
        std::env::set_var("RUSTYNEKO_POLL_SECONDS", "0");
        assert!(HeadlessConfig::from_env().is_ok());
        match previous {
            Some(value) => std::env::set_var("RUSTYNEKO_POLL_SECONDS", value),
            None => std::env::remove_var("RUSTYNEKO_POLL_SECONDS"),
        }
    }

    #[test]
    fn scheduler_wait_disables_polling_and_jitters_intervals() {
        assert!(scheduler_wait(0).is_none());
        for _ in 0..20 {
            let wait = scheduler_wait(3_600).unwrap();
            assert!(wait >= Duration::from_secs(3_420));
            assert!(wait <= Duration::from_secs(3_780));
            let short = scheduler_wait(60).unwrap();
            assert!(short >= Duration::from_secs(60));
            assert!(short <= Duration::from_secs(63));
        }
    }

    #[test]
    fn scheduler_cadence_is_measured_from_the_check_start() {
        let started = tokio::time::Instant::now();
        let interval = Duration::from_secs(600);
        let deadline = next_run_start(started, interval);
        assert!(deadline >= started + interval);
        assert!(deadline <= started + interval + Duration::from_millis(1));

        let overrun = tokio::time::Instant::now() - Duration::from_secs(10);
        let before = tokio::time::Instant::now();
        let deadline = next_run_start(overrun, Duration::from_secs(5));
        assert!(deadline >= before + SCHEDULER_MIN_GAP);
    }

    #[test]
    fn interval_changes_rearm_from_the_previous_start() {
        let started = tokio::time::Instant::now();
        let changed = scheduler_wait(120).unwrap();
        let deadline = next_run_start(started, changed);
        assert!(deadline >= started + Duration::from_secs(114));
        assert!(deadline <= started + Duration::from_secs(126));
    }

    #[test]
    fn staging_dir_defaults_next_to_downloads() {
        assert_eq!(
            default_staging_dir(std::path::Path::new("/downloads")),
            std::path::Path::new("/downloads/.staging")
        );
    }

    #[tokio::test]
    async fn cached_cover_does_not_wait_for_the_request_gate() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        state.bookmarks = Arc::new(Mutex::new(vec![Bookmark {
            cover_url: Some("https://temp.compsci88.com/covers/example.jpg".to_owned()),
            ..bookmark_with_markers("", "")
        }]));
        let cache_path = cover_cache_path(
            &state.storage_path,
            Provider::WeebCentral,
            "01TEST",
            "https://temp.compsci88.com/covers/example.jpg",
        );
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"cached-cover").unwrap();

        let app = build_router(state.clone(), ApiAuth::default());
        let gate = state.request_gate.lock().await;
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            app.oneshot(
                Request::get("/api/covers/weebcentral/01TEST")
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .expect("a cached cover must not wait for the request gate")
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(gate);
    }

    #[tokio::test]
    async fn cached_cover_supports_conditional_gets() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        state.bookmarks = Arc::new(Mutex::new(vec![Bookmark {
            cover_url: Some("https://temp.compsci88.com/covers/example.jpg".to_owned()),
            ..bookmark_with_markers("", "")
        }]));
        let cache_path = cover_cache_path(
            &state.storage_path,
            Provider::WeebCentral,
            "01TEST",
            "https://temp.compsci88.com/covers/example.jpg",
        );
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"cached-cover").unwrap();

        let app = build_router(state.clone(), ApiAuth::default());
        let first = app
            .clone()
            .oneshot(
                Request::get("/api/covers/weebcentral/01TEST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first
            .headers()
            .get(header::ETAG)
            .expect("cover responses must carry an ETag")
            .to_str()
            .unwrap()
            .to_owned();

        let second = app
            .clone()
            .oneshot(
                Request::get("/api/covers/weebcentral/01TEST")
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            second
                .headers()
                .get(header::ETAG)
                .unwrap()
                .to_str()
                .unwrap(),
            etag
        );
        assert_eq!(
            second
                .headers()
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap(),
            "private, max-age=3600"
        );
        assert!(
            axum::body::to_bytes(second.into_body(), 64)
                .await
                .unwrap()
                .is_empty(),
            "a 304 must not repeat the image body"
        );

        // A different representation (the cache file changed) must be served.
        fs::write(&cache_path, b"cached-cover-v2").unwrap();
        let third = app
            .oneshot(
                Request::get("/api/covers/weebcentral/01TEST")
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(third.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn bookmark_reads_do_not_wait_for_a_pending_write() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        state.bookmarks = Arc::new(Mutex::new(vec![bookmark_with_markers("", "")]));
        let app = build_router(state.clone(), ApiAuth::default());
        let write_guard = state.write_lock.lock().await;
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            app.oneshot(Request::get("/api/bookmarks").body(Body::empty()).unwrap()),
        )
        .await
        .expect("a slow bookmark write must not block readers")
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(write_guard);
    }

    #[tokio::test]
    async fn scheduler_write_failure_keeps_the_previous_interval() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();
        let mut state = test_state(None);
        // The parent of scheduler.json is a regular file, so the persistence
        // attempt fails before the watcher is updated.
        state.storage_path = blocker.join("data").join("bookmarks.json");
        let schedule = state.poll_interval.lock().await.subscribe();
        let app = build_router(state.clone(), ApiAuth::default());
        let response = app
            .oneshot(
                Request::put("/api/settings/scheduler")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"poll_interval_seconds": 3_600}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!schedule.has_changed().unwrap());
        assert_eq!(*schedule.borrow(), 0);
    }

    #[test]
    fn staging_tempdir_lives_under_the_downloads_volume() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = test_state(None).config;
        config.download_dir = temp.path().to_path_buf();
        config.staging_dir = default_staging_dir(&config.download_dir);
        let staging = staging_tempdir(&config)
            .unwrap()
            .expect("CBZ mode must stage on disk");
        let staging_path = staging.path().to_path_buf();
        assert_eq!(staging_path.parent().unwrap(), config.staging_dir.as_path());
        assert!(staging_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".rustyneko-"));
        drop(staging);
        assert!(!staging_path.exists());

        config.export_cbz = false;
        assert!(staging_tempdir(&config).unwrap().is_none());
    }

    #[tokio::test]
    async fn logo_asset_is_served_as_png() {
        let app = router(None);
        let response = app
            .oneshot(
                Request::get("/assets/logo.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
    }

    #[tokio::test]
    async fn runtime_settings_persist_and_clamp_provider_delays() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        let app = build_router(state.clone(), ApiAuth::default());
        let response = app
            .clone()
            .oneshot(
                Request::put("/api/settings")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "auto_download": true,
                            "export_cbz": false,
                            "mangadex_language": "fr",
                            "naming_template": "{series}/Vol/{chapter}",
                            "log_enabled": true,
                            "weebcentral_delay_ms": 100,
                            "mangadex_delay_ms": 500,
                            "mangapill_delay_ms": 1100,
                            "mangadot_delay_ms": 1200
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 64)
            .await
            .unwrap();
        let saved: RuntimeSettings = serde_json::from_slice(&body).unwrap();
        assert!(saved.auto_download);
        assert!(!saved.export_cbz);
        assert_eq!(saved.mangadex_language, "fr");
        assert_eq!(saved.naming_template, "{series}/Vol/{chapter}");
        assert!(saved.log_enabled);
        assert_eq!(saved.weebcentral_delay_ms, 900);
        assert_eq!(saved.mangadex_delay_ms, 1600);
        assert_eq!(saved.mangapill_delay_ms, 1100);
        assert_eq!(saved.mangadot_delay_ms, 1200);
        let persisted: RuntimeSettings = read_json(&directory.path().join("settings.json"))
            .unwrap()
            .unwrap();
        assert_eq!(persisted, saved);
    }

    #[tokio::test]
    async fn activity_history_persists_to_disk() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        set_activity(
            &state,
            "One Piece",
            "Ch. 1",
            "downloaded",
            "Chapitre téléchargé",
        )
        .await;
        let saved: Vec<ActivityItem> = read_json(&directory.path().join("activity.json"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].series, "One Piece");
        assert_eq!(saved[0].chapter, "Ch. 1");
        assert!(saved[0].updated_at > 0);
    }

    #[tokio::test]
    async fn download_history_keeps_last_20_files_persisted_and_exposed() {
        let directory = tempfile::tempdir().unwrap();
        let download_dir = directory.path().join("downloads");
        let custom_dir = directory.path().join("custom");
        let mut state = test_state(None);
        state.storage_path = directory.path().join("bookmarks.json");
        state.config.download_dir = download_dir.clone();

        for idx in 1..=22 {
            let output_path = if idx == 22 {
                custom_dir.join("Berserk").join("Ch. 22.cbz")
            } else {
                download_dir
                    .join("One Piece")
                    .join(format!("Ch. {idx}.cbz"))
            };
            let snapshot = push_download_history(
                &state,
                if idx == 22 { "Berserk" } else { "One Piece" },
                &format!("Ch. {idx}"),
                Provider::WeebCentral,
                &CompletedDownloadInfo {
                    output_path,
                    pages: 10 + idx,
                    size_bytes: 1000 * idx as u64,
                },
            )
            .await;
            persist_download_history(&state, snapshot).await;
        }

        // Re-downloading an existing file moves it to the top without duplicating.
        let snapshot = push_download_history(
            &state,
            "One Piece",
            "Ch. 5",
            Provider::WeebCentral,
            &CompletedDownloadInfo {
                output_path: download_dir.join("One Piece").join("Ch. 5.cbz"),
                pages: 15,
                size_bytes: 5555,
            },
        )
        .await;
        persist_download_history(&state, snapshot).await;

        let saved: Vec<DownloadHistoryItem> =
            read_json(&directory.path().join("download-history.json"))
                .unwrap()
                .unwrap();
        assert_eq!(saved.len(), DOWNLOAD_HISTORY_LIMIT);
        assert_eq!(saved[0].series, "One Piece");
        assert_eq!(saved[0].chapter, "Ch. 5");
        assert_eq!(saved[0].file, "One Piece/Ch. 5.cbz");
        assert_eq!(saved[0].size_bytes, 5555);
        assert_eq!(saved[1].series, "Berserk");
        assert_eq!(
            saved[1].file,
            custom_dir
                .join("Berserk")
                .join("Ch. 22.cbz")
                .display()
                .to_string()
        );
        assert!(!saved.iter().any(|item| item.chapter == "Ch. 1"));
        assert!(!saved.iter().any(|item| item.chapter == "Ch. 2"));
        assert_eq!(
            saved.iter().filter(|item| item.chapter == "Ch. 5").count(),
            1
        );

        let app = build_router(state, ApiAuth::default());
        let response = app
            .oneshot(
                Request::get("/api/downloads/history")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let returned: Vec<DownloadHistoryItem> = serde_json::from_slice(&body).unwrap();
        assert_eq!(returned, saved);
    }

    #[test]
    fn dashboard_ui_reflects_updated_theme_and_layout() {
        assert!(HTML.contains("/assets/logo.png"));
        assert!(HTML.contains("id=\"next-refresh\""));
        assert!(HTML.contains("--accent:#e87a3d"));
        assert!(HTML.contains("background:radial-gradient(ellipse at 75% -20%,#4a2515 0,transparent 48%) no-repeat fixed,var(--bg)"));
        assert!(!HTML.contains("Type de contenu"));
        assert!(!HTML.contains("· ${t(\"Suivi\",\"Following\")}"));
        assert!(!HTML.contains("Activé · CBZ"));
        assert!(HTML.contains("id=\"setting-export-cbz\""));
        assert!(HTML.contains("id=\"setting-mangadex-lang\""));
        assert!(HTML.contains("id=\"setting-naming-template\""));
        assert!(HTML.contains("id=\"downloads-history\""));
        assert!(HTML.contains("/api/downloads/history"));
    }

    #[test]
    fn writable_directory_is_created_and_accepted() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("config").join("nested");
        ensure_writable_dir(&directory, "data directory").unwrap();
        assert!(directory.is_dir());
        // The probe is removed again, so the data directory stays clean.
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
    }

    #[test]
    fn unwritable_directory_reports_the_ownership_fix() {
        let root = tempfile::tempdir().unwrap();
        let blocker = root.path().join("config");
        fs::write(&blocker, b"not a directory").unwrap();
        let error = ensure_writable_dir(&blocker.join("data"), "data directory")
            .expect_err("a file cannot host the data directory")
            .to_string();
        assert!(error.contains("is not writable"), "{error}");
        assert!(error.contains("chown -R 10001:10001"), "{error}");
        assert!(error.contains("docs/DOCKER.md"), "{error}");
    }

    #[test]
    fn containing_directory_handles_a_bare_file_name() {
        assert_eq!(
            containing_directory(std::path::Path::new("bookmarks.json")),
            std::path::Path::new(".")
        );
    }
}
