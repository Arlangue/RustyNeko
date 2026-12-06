# AGENT.md — AI Agent Handoff Guide

This document describes the architecture, conventions, and key invariants of
**RustyNeko** so any AI agent (or developer) can pick up work immediately and
safely.

---

## 1. Context & Scope

**RustyNeko** is the native Rust port of the **HakuNeko** manga manager and
downloader.

- **Active Rust codebase**: Located in the Cargo workspace (`Cargo.toml` →
  `native/Cargo.toml`, crate `rustyneko`, Rust 2021). Legacy Electron/Polymer
  files (`src/`, `package.json`, `build-*.js`, `res/`, `assets/`, `redist/`)
  have been removed from the repository.
- **Strict scope**: **Manga only** (no anime connectors).
- **Supported native connectors**:
  1. **WeebCentral** (primary source, HTML + HTMX scraping)
  2. **MangaDex** (official v5 API + `@Home`)
  3. **MangaPill** (HTML scraping based on HaruNeko selectors)
  4. **Kagane** (`kagane.rs`)
  5. **MangaDot** (`mangadot.rs`)
- **Mihon / Tachiyomi compatibility** (`mihon.rs`): Pure-Rust reader for
  `index.pb` (Keiyoushi) / `index.min.json` extension repositories and
  `.tachibk` / `.proto.gz` backup import mapped to native RustyNeko providers
  (no JVM or Android APK execution).

---

## 2. Execution Modes

The single `rustyneko` binary exposes multiple modes via `clap`
(`native/src/main.rs`):

| Mode | Command | Cargo Feature | Description |
| :--- | :--- | :--- | :--- |
| **Desktop GUI** | `cargo run -p rustyneko -- ui` | `gui` (default) | Native `eframe` / `egui` 0.29 UI (library, search, discovery, CBZ downloads, built-in reader, themes). |
| **Direct CBZ Reader** | `cargo run -p rustyneko -- read <path.cbz>` | `gui` (default) | Opens a `.cbz` archive or chapter directory directly in the lightweight `egui` reader. |
| **Headless / NAS Server** | `cargo run --no-default-features -p rustyneko -- headless --bind 127.0.0.1:8765` | none (`--no-default-features`) | `axum` HTTP server + periodic scheduler + embedded SPA dashboard + lightweight web CBZ reader. |
| **CLI** | `search`, `chapters`, `download [--cbz]`, `mihon-repo`, `import-tachibk` | none | Terminal commands supporting `--provider weebcentral\|mangadex\|mangapill\|kagane\|mangadot`. |

---

## 3. Rust Source Map (`native/src/`)

| File | Responsibility |
| :--- | :--- |
| `main.rs` | CLI entrypoint (`clap`), `reqwest` client setup, dispatches `ui`, `read`, `headless`, `search`, `chapters`, `download`, `mihon-repo`, `import-tachibk`. |
| `provider.rs` | `Provider` enum (`WeebCentral`, `MangaDex`, `MangaPill`, `Kagane`, `MangaDot`), strict HTTPS series/chapter URL validation, chapter markers. |
| `connector.rs` | Side-effect-free HTML parsers (`scraper`) for **WeebCentral** (`parse_search_results`, `parse_homepage_results`, `parse_chapters`, `parse_image_urls`), anti-bot interstitial detection (`validate_site_response`), magic-byte image extension detection (`image_extension_from_content`). |
| `mangadex.rs` | MangaDex v5 API client (`search`, `list_chapters`, `chapter_pages` via `@Home`), `429 Retry-After` handling, strict `@Home` host validation (`uploads.mangadex.org`, `*.mangadex.network`), scanlation group preservation. |
| `mangapill.rs` | **MangaPill** HTML connector (`search`, `list_chapters`, `page_urls`), off-site redirect blocking, anti-bot detection. |
| `kagane.rs` | **Kagane** connector (`search`, `list_chapters`, `page_urls`), series/chapter UUID validation, verification response detection. |
| `mangadot.rs` | **MangaDot** connector (`search`, `list_chapters`, `page_urls`), URL validation and chapter parsing. |
| `archive.rs` | Atomic `.cbz` creation (`publish_cbz` via temporary file + `validate_generated_pages`, `ComicInfo.xml` generation), Windows/POSIX path sanitization (`safe_path_component`), existing download detection (RustyNeko + legacy HakuNeko `Series/Chapter X.cbz` layout). |
| `downloader.rs` | Shared sequential page downloader (`download_pages`, `DownloadOptions`) with per-page pacing and HTML/empty-page validation, used by CLI, headless server, and desktop UI. |
| `bookmark_import.rs` | Legacy `hakuneko.bookmarks` JSON import (10 MiB / 10,000-entry limits, deduplication, unsupported connector reporting). |
| `mihon.rs` | Pure-Rust Protobuf wire decoder for Mihon repositories (`index.pb` Keiyoushi / `index.min.json`) and `.tachibk` (`.proto.gz`) backup import. |
| `reader.rs` | Native reader state (`ReaderState` for folders and `.cbz` with current-page memory cache, `Contain`/`Width`/`Original` fit modes) and reading progress persistence (`ProgressStore`). *(Gated by `#[cfg(feature = "gui")]`)* |
| `theme.rs` | 6 dark presets + custom palette persisted in `theme.json`. *(Gated by `#[cfg(feature = "gui")]`)* |
| `gui.rs` | Full `eframe`/`egui` desktop app (~4,540 lines): UI state, dedicated worker thread, chapter/discovery caches, notifications, library/search/settings/reader views. *(Gated by `#[cfg(feature = "gui")]`)* |
| `headless.rs` | `axum` HTTP server for NAS/Docker: `/api/health`, `/api/bookmarks`, `/api/bookmarks/import`, `/api/bookmarks/import-tachibk`, `/api/mihon/extensions`, `/api/search`, `/api/activity`, `/api/check`, `/api/library`, `/api/library/pages`, `/api/library/page` + `tokio` scheduler. |
| `headless.html` | Embedded SPA web UI (library, search, lightweight CBZ reader, admin/import & Mihon catalog). |

---

## 4. Storage, Configuration & Deployment

- **Desktop GUI**:
  - Bookmarks, preferences (`preferences.json`), discovery cache (`discovery.json`), notifications, and progress (`reading-progress.json`) are stored in `dirs_next::data_local_dir()/RustyNeko`; themes live in `config_dir()/RustyNeko/theme.json`.
  - Downloads are organized per series: `<download_dir>/<Series>/<Chapter>.cbz` (or `<Chapter>/` folder when CBZ export is disabled).
- **Headless / Docker / Synology**:
  - `HAKUNEKO_*` environment variables:
    - `HAKUNEKO_DATA_DIR` (container default `/config`)
    - `HAKUNEKO_DOWNLOAD_DIR` (container default `/downloads`)
    - `HAKUNEKO_POLL_SECONDS` (`900` in `Dockerfile`/`docker-compose.yml`, `21600` in `HeadlessConfig::from_env`, `0` disables the scheduler)
    - `HAKUNEKO_AUTO_DOWNLOAD` (`true`/`false`)
    - `HAKUNEKO_EXPORT_CBZ` (`true`/`false`)
    - `HAKUNEKO_REQUEST_DELAY_MS` (enforced floor: `900` ms)
  - Containerization: `Dockerfile` (multi-stage `rust:1-bookworm` → `debian:bookworm-slim`, non-root user `10001:10001`), `docker-compose.yml`, guide in `docs/SYNOLOGY_DOCKER.md`.

---

## 5. Mandatory Rules & Invariants

1. **No anti-bot / CAPTCHA bypassing**: If a site returns an interstitial (Cloudflare, "Verify you are human", etc.), the request **must stop cleanly** with a clear error (`validate_site_response` / `validate_response`).
2. **Respectful request pacing**: Requests remain sequential with delays (≥ 900 ms for WeebCentral/MangaPill, ≥ 1,600 ms for MangaDex, honoring `Retry-After` on HTTP 429).
3. **URL and path safety**:
   - Accept `https://` only and strictly validate allowed hosts per connector (`Provider::from_series_url`, `ensure_at_home_host`).
   - Always sanitize series/chapter names via `archive::safe_path_component` before touching disk.
   - In the web CBZ reader (`headless.rs`), `resolve_cbz_path` rejects `.`, `..`, `/`, `\`, and non-`.cbz` filenames to prevent path traversal outside `download_dir`.
4. **MangaDex web policy**: Never expose or hotlink MangaDex cover URLs to the web dashboard (`cover_url = None`).
5. **Atomic writes**: CBZ files are built outside the library (`tempfile`) and validated (`validate_generated_pages`) before `persist`; `bookmarks.json` writes via `.json.tmp` + `sync_all` + `rename`.

---

## 6. Verification Commands

Run before any validation or commit (aligned with `.github/workflows/rust-native.yml`):

```powershell
# Formatting
cargo fmt --all -- --check

# Linting (desktop and headless)
cargo clippy --locked --all-targets -p rustyneko -- -D warnings
cargo clippy --locked --all-targets --no-default-features -p rustyneko -- -D warnings

# Desktop unit tests and build
cargo test --locked -p rustyneko

# Headless tests and build (no GUI dependencies, NAS/Linux target)
cargo test --locked -p rustyneko --no-default-features
cargo check --locked --no-default-features -p rustyneko
```

`#[ignore]` tests exist for live WeebCentral verification (run manually only when needed).

---

## 7. Adding a New Manga Connector

1. Add the variant to `Provider` (`native/src/provider.rs`) with strict HTTPS series and chapter URL validation.
2. Create `native/src/<source>.rs` containing typed network calls and side-effect-free HTML/JSON parsers (with anti-bot detection).
3. Wire the connector into:
   - `main.rs` (CLI `search`, `chapters`, `download`)
   - `headless.rs` + `headless.html` (UI selector + `search_manga`, `load_remote_chapters`, `download_chapter`)
   - `gui.rs` (search, chapter listing, download, per-provider delay)
   - `bookmark_import.rs` (`provider_from_legacy_id`, `legacy_series_url`) and `mihon.rs` (`detect_native_provider`, `resolve_backup_series`)

---

## 8. Known Technical Debt

- **Desktop CPU/GPU idle usage**: `gui.rs` currently calls `ctx.request_repaint_after(Duration::from_millis(120))` unconditionally every frame; replacing this with event-driven `ctx.request_repaint()` from the worker thread will drop idle CPU/GPU to ~0%.
- **Download pipeline consolidation**: Page-by-page download logic is shared via `downloader.rs` (`download_pages`); minor duplication remains around CBZ creation helpers (`create_cbz_with_credits` in `headless.rs` vs `archive::create_cbz_from_dir`).
- **`gui.rs` size** (~4,540 lines): Should be split into submodules (`state`, `worker`, `views`).
- **MangaDex language filter mismatch**: `main.rs` and `gui.rs` filter on `Some("en")`, while `headless.rs` passes `None` (all languages).
- **Minor `dead_code` warnings** on unused metadata fields/helpers.
