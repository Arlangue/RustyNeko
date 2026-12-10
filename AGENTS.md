# AGENTS.md — AI Agent Handoff Guide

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
  4. **MangaDot** (`mangadot.rs`)
- **Mihon / Tachiyomi compatibility** (`mihon.rs`): Pure-Rust `.tachibk` /
  `.proto.gz` backup import mapped to native RustyNeko providers (no JVM or
  Android APK execution).

---

## 2. Execution Modes

The single `rustyneko` binary exposes multiple modes via `clap`
(`native/src/main.rs`):

| Mode | Command | Cargo Feature | Description |
| :--- | :--- | :--- | :--- |
| **Desktop GUI** | `cargo run -p rustyneko -- ui` | `gui` (default) | Native `eframe` / `egui` 0.29 UI (library, search, discovery, CBZ downloads, built-in reader, themes). |
| **Direct CBZ Reader** | `cargo run -p rustyneko -- read <path.cbz>` | `gui` (default) | Opens a `.cbz` archive or chapter directory directly in the lightweight `egui` reader. |
| **Headless Server** | `cargo run --no-default-features -p rustyneko -- headless --bind 127.0.0.1:8765` | none (`--no-default-features`) | `axum` HTTP server + periodic scheduler + embedded web dashboard and JSON API. |
| **CLI** | `search`, `chapters`, `download [--cbz]`, `import-tachibk` | none | Terminal commands supporting `--provider weebcentral\|mangadex\|mangapill\|mangadot`. |

---

## 3. Operating RustyNeko from an agent

An agent with terminal access can use the native CLI to search sources, list
chapters, or download a chapter to a chosen directory. Run `rustyneko --help` or
`rustyneko <command> --help` for parameters and provider options.
With `download --cbz`, the CLI stages only the requested chapter's pages
and publishes the verified archive beside the output directory.

An HTTP client can control the headless service started from the binary or
with Docker. Use the JSON responses for agent workflows.

| Request | Purpose |
| --- | --- |
| `GET /api/health` | Read health and active settings. The `connector` field lists the supported connectors; it is not the active selection. |
| `GET /api/settings`, `PUT /api/settings` | Read or update persisted runtime settings such as automatic downloads, CBZ export, MangaDex chapter language, and connector delays |
| `GET /api/search?q=One%20Piece&provider=weebcentral` | Search a connector by title |
| `GET /api/bookmarks` | List followed series |
| `POST /api/bookmarks` | Follow a series with JSON fields `title`, `url`, and `provider` |
| `PUT /api/bookmarks/:provider/:id/destination` | Set or clear a series destination (`{"destination": "/path"}` or `{"destination": null}`) |
| `GET /api/destinations`, `POST /api/destinations` | List allowed download destinations / register an existing folder (`{"path": "/path"}`) |
| `POST /api/bookmarks/import`, `POST /api/bookmarks/import-rustyneko` | Import a HakuNeko `hakuneko.bookmarks` file or a RustyNeko `bookmarks.json` |
| `POST /api/bookmarks/import-tachibk` | Import a Mihon `.tachibk` backup |
| `GET /api/covers/:provider/:id` | Fetch a cached cover image |
| `DELETE /api/bookmarks/:provider/:id` | Remove a followed series by provider and series ID |
| `PUT /api/settings/scheduler` | Persist the check interval (`{"poll_interval_seconds": N}`; `0` disables, otherwise 60 s to one year) |
| `POST /api/check`, `GET /api/check/progress` | Check followed titles and poll the running check. The optional JSON field `download` overrides the server setting for this run. Add `"bookmark":{"provider":"weebcentral","id":"<series-id>"}` to check one followed series. |
| `GET /api/downloads` | List chapter downloads in progress with page progress |
| `GET /api/downloads/history` | List the last 20 completed chapter downloads |
| `GET /api/activity` | Read recent check and download activity |
| `GET /api/library` | List downloaded CBZ archives under the default download directory |
| `GET /api/library/pages`, `GET /api/library/page` | Inspect an archive's pages using the series and chapter filenames |
| `POST /api/auth/logout` | Clear the authentication cookie |

A check starts asynchronously with HTTP 202. A targeted check returns 404
if the series is absent. A conflicting request returns 409 when either check
targets a single series. Match `check_id` when polling progress for a specific
run. The dashboard's per-series refresh button uses this same API.

Set `RUSTYNEKO_AUTH_TOKEN` (or `RUSTYNEKO_AUTH_TOKEN_FILE` for Docker secrets)
to require authentication on the dashboard and every route above. Accepted
forms: `Authorization: Bearer <token>`, `X-Auth-Token`, the `rustyneko_token`
cookie, or a `?token=<token>` link; when no valid cookie is present, opening
the link exchanges the token for an `HttpOnly; SameSite=Strict` cookie and
redirects to the same URL without it. With an existing cookie, the page is
served directly and the token can remain in the URL. Without a token the API is
open, so only bind it to loopback; the server prints a warning when bound
elsewhere.

`GET /api/library` only scans `RUSTYNEKO_DOWNLOAD_DIR`. Archives stored in
per-manga destinations are not listed yet.

The server accepts only loopback `Host` values by default; add a reverse-proxy
hostname with `RUSTYNEKO_ALLOWED_HOSTS` (comma-separated). Mutating routes
require `Content-Type: application/json` (or a binary type for `.tachibk`
imports) so a cross-site form cannot drive them. Set
`RUSTYNEKO_COOKIE_SECURE=true` when the dashboard is served over HTTPS.
`GET /healthz` is public and intended for container health checks.

See the [Docker guide](docs/DOCKER.md) for deployment and API access.

---

## 4. Rust Source Map (`native/src/`)

| File | Responsibility |
| :--- | :--- |
| `main.rs` | CLI entrypoint (`clap`), `reqwest` client setup, dispatches `ui`, `read`, `headless`, `search`, `chapters`, `download`, `import-tachibk`. |
| `provider.rs` | `Provider` enum (`WeebCentral`, `MangaDex`, `MangaPill`, `MangaDot`), strict HTTPS series/chapter URL validation, chapter markers. |
| `connector.rs` | Side-effect-free HTML parsers (`scraper`) for **WeebCentral** (`parse_search_results`, `parse_homepage_results`, `parse_chapters`, `parse_image_urls`), anti-bot interstitial detection (`validate_site_response`), magic-byte image extension detection (`image_extension_from_content`). |
| `mangadex.rs` | MangaDex v5 API client (`search`, `list_chapters`, `chapter_pages` via `@Home`), `429 Retry-After` handling, strict `@Home` host validation (`uploads.mangadex.org`, `*.mangadex.network`), scanlation group preservation. |
| `mangapill.rs` | **MangaPill** HTML connector (`search`, `list_chapters`, `page_urls`), off-site redirect blocking, anti-bot detection. |
| `mangadot.rs` | **MangaDot** connector (`search`, `list_chapters`, `page_urls`), URL validation and chapter parsing. |
| `archive.rs` | Atomic `.cbz` creation (`publish_cbz` via temporary file + `validate_generated_pages`, `ComicInfo.xml` generation), Windows/POSIX path sanitization (`safe_path_component`), existing download detection (RustyNeko + legacy HakuNeko `Series/Chapter X.cbz` layout). |
| `downloader.rs` | Shared sequential page downloader for the CLI and desktop, with per-page pacing, transient HTTP retries, and HTML/empty-page validation. JPEG XL pages are converted to WebP when decoding succeeds. |
| `media.rs` | Image format policy shared by downloader, reader, PDF export and headless page serving: decodable/transcodable extension lists, `jxl-oxide` decoder registration, `transcode_page` (lossless WebP, 40 MP limit). |
| `anilist.rs` | AniList connection: token-first credentials in `anilist.json`, implicit-grant token capture, authorization-code flow, `state` check on callbacks, loopback listener, `ShellExecuteW` URL opening. *(Gated by `#[cfg(feature = "gui")]`)* |
| `logger.rs` | Optional file logging (`RUSTYNEKO_LOG_ENABLED`), size-capped log rotation. |
| `test_support.rs` | Unit-test only: isolated data/config root under `%TEMP%\rustyneko-tests-<pid>` so tests never touch the real bookmarks, preferences or theme. |
| `locale.rs` | French/English UI strings and localized formatting helpers. |
| `bookmark_import.rs` | Legacy `hakuneko.bookmarks` JSON import (10 MiB / 10,000-entry limits, deduplication, unsupported connector reporting). |
| `mihon.rs` | Pure-Rust Protobuf wire decoder for `.tachibk` (`.proto.gz`) backup import. |
| `reader.rs` | Native reader state (`ReaderState` for folders and `.cbz` with current-page memory cache, `Contain`/`Width`/`Original` fit modes), on-demand JPEG XL transcoding, and reading progress persistence (`ProgressStore`). *(Gated by `#[cfg(feature = "gui")]`)* |
| `theme.rs` | 13 presets and a custom palette persisted in `theme.json`. RustyNeko is the default preset. *(Gated by `#[cfg(feature = "gui")]`)* |
| `storage.rs` | Resolves the system data and configuration roots together, selects portable `userdata`, and copies profile files during fallback. |
| `gui.rs` | Native `eframe`/`egui` desktop app: UI state, request workers, chapter/discovery caches, notifications, library/search/settings/reader views. *(Gated by `#[cfg(feature = "gui")]`)* |
| `headless.rs` | Headless `axum` server and the HTTP routes above. Owns runtime settings, the scheduler, downloads, the CBZ library, and optional token authentication. |
| `headless.html` | Embedded web dashboard for library, search, activity, and administration. |

---

## 5. Storage, Configuration & Deployment

- **Desktop GUI**:
  - Bookmarks, discovery caches, notifications, and reading progress live under `data_local_dir()/RustyNeko`. `new-chapters.json` keeps the 20 latest released chapters as a history (including downloaded ones), while `pending-chapters.json` tracks undownloaded notifications used by the bell and automatic downloads. Preferences and themes live under `config_dir()/RustyNeko`.
  - AniList credentials and access token live in `config_dir()/RustyNeko/anilist.json`. The default OAuth redirect URL is `http://localhost:53682/anilist/callback` (register it in the AniList developer application); the AniList `auth pin` URL can be used with the manual code/token field instead.
  - An existing `userdata` folder next to the executable is the portable profile for both data and configuration. If either system root is unwritable, RustyNeko uses a writable `userdata` folder and copies known profile files into it without replacing existing copies. A custom bookmarks path remains in effect.
  - English is used until a language is selected. Automatic checks run every 60 minutes by default. Automatic downloads are opt-in. The Linux desktop uses `notify-send` to deliver notifications.
  - Downloads are organized per series: `<download_dir>/<Series>/<Chapter>.cbz` (or `<Chapter>/` folder when CBZ export is disabled).
- **Headless service and Docker**:
  - `RUSTYNEKO_*` environment variables:
    - `RUSTYNEKO_DATA_DIR` (explicit server profile root, `/config` in the container, takes precedence over system and portable storage)
    - `RUSTYNEKO_DOWNLOAD_DIR` (container default `/downloads` on Linux; the platform download folder under `RustyNeko/` elsewhere)
    - `RUSTYNEKO_DESTINATION_ROOTS` (extra absolute download roots inside the container, separated by the platform path separator)
    - `RUSTYNEKO_POLL_SECONDS` (`21600` in `Dockerfile`, `docker-compose.yml` and `HeadlessConfig::from_env`; `0` disables the scheduler, otherwise `60` to `31536000` seconds)
    - `RUSTYNEKO_AUTO_DOWNLOAD` (defaults to `false`)
    - `RUSTYNEKO_EXPORT_CBZ` (`true`/`false`)
    - `RUSTYNEKO_STAGING_DIR` (temporary chapter pages, defaults to `<download_dir>/.staging`)
    - `RUSTYNEKO_REQUEST_DELAY_MS` (optional legacy base delay for every connector without a dedicated value; unset keeps the per-connector defaults, and the generic request delay falls back to `1200`)
    - `RUSTYNEKO_WEEBCENTRAL_DELAY_MS`, `RUSTYNEKO_MANGADEX_DELAY_MS`, `RUSTYNEKO_MANGAPILL_DELAY_MS`, `RUSTYNEKO_MANGADOT_DELAY_MS` (per-connector overrides; defaults match the desktop preferences: 2,500 / 1,600 / 1,200 / 1,200 ms. Empty falls back to the base delay or these defaults.)
    - `RUSTYNEKO_AUTH_TOKEN` (optional shared secret; when unset the API is open and should stay on loopback)
    - `RUSTYNEKO_AUTH_TOKEN_FILE` (read the token from a Docker secret; takes precedence over `RUSTYNEKO_AUTH_TOKEN`)
    - `RUSTYNEKO_ALLOWED_HOSTS` (extra comma-separated `Host` values for a reverse proxy)
    - `RUSTYNEKO_COOKIE_SECURE` (`true` adds the `Secure` flag when served over TLS)
    - `RUSTYNEKO_MANGADEX_LANG` (MangaDex chapter language, default `en`; `all` or an empty value includes every language)
    - `RUSTYNEKO_LOG_ENABLED` (`true`/`false`, file logging)
    - `RUSTYNEKO_NAMING_TEMPLATE` (optional download path, e.g. `{series}/Chapitre {number}`; `{number}` extracts the chapter number from its title)
  - Runtime preferences saved in `settings.json` and the interval in `scheduler.json` take precedence over their environment defaults.
  - The headless server checks that the data directory, the download directory and (with CBZ export) the staging directory are writable before binding its port, and exits with `chown`/`PUID`/`PGID` instructions when a bind mount is root-owned or read-only.
  - Containerization: `Dockerfile` (multi-stage pinned `rust:1-bookworm` → `debian:bookworm-slim`, non-root user `10001:10001`, `/healthz` healthcheck), hardened `docker-compose.yml` (`read_only`, `cap_drop: ALL`, `no-new-privileges`, tmpfs `/tmp`), guide in `docs/DOCKER.md`.

---

## 6. Mandatory Rules & Invariants

1. **No anti-bot / CAPTCHA bypassing**: If a site returns an interstitial (Cloudflare, "Verify you are human", etc.), the request **must stop cleanly** with a clear error (`validate_site_response` / `validate_response`).
2. **Request pacing**. The shared request defaults are 2,500 ms for WeebCentral,
   1,600 ms for MangaDex, and 1,200 ms for MangaPill and MangaDot. The headless
   service floors its per-connector delays at 900 / 1,600 / 900 / 900 ms.
   The desktop's WeebCentral chapter delay and MangaDex page delay can be zero.
   Desktop WeebCentral page transfers have no added delay, while desktop
   MangaDex `@Home` pages default to 500 ms. CLI WeebCentral pages use 1,200 ms,
   and CLI MangaDex pages use 1,600 ms. CLI and desktop page transfers use the
   shared retry logic for HTTP 429 and transient gateway failures. Headless
   chapter page transfers pace independently of the request gate.
3. **URL and path safety**:
   - Accept `https://` only and strictly validate allowed hosts per connector (`Provider::from_series_url`, `ensure_at_home_host`).
   - Always sanitize series/chapter names via `archive::safe_path_component` before touching disk.
   - In the headless CBZ API (`headless.rs`), `resolve_cbz_path` rejects `.`, `..`, `/`, `\`, and non-`.cbz` filenames to prevent path traversal outside `download_dir`.
   - The headless server accepts loopback `Host` values plus `RUSTYNEKO_ALLOWED_HOSTS`, requires JSON/binary content types on mutating routes, and caps chapter pages (`MAX_PAGE_DOWNLOAD_BYTES`, `MAX_PAGES_PER_CHAPTER`) while rejecting non-HTTPS/private image hosts.
4. **MangaDex web policy**: Never expose or hotlink MangaDex cover URLs to the web dashboard (`cover_url = None`).
5. **File publication**. Build a CBZ as a temporary sibling of the final archive,
   validate the generated pages, then publish it with `persist`. The headless
   server writes JSON through a synced temporary sibling. Desktop bookmarks,
   preferences, and caches use `theme::write_config_file`, which also provides a
   direct-write fallback if temporary publication fails.
6. **Decodable pages**. `media.rs` converts supported JPEG XL pages to lossless
   WebP. The downloaders retain the original page if conversion fails. Keep
   format lists aligned with the capabilities in `media.rs`.

---

## 7. Verification Commands

Run before any validation or commit (aligned with `.github/workflows/rust-native.yml`):

```powershell
# Formatting
cargo fmt --all -- --check

# Linting (desktop and headless)
cargo clippy --locked --all-targets -p rustyneko -- -D warnings
cargo clippy --locked --all-targets --no-default-features -p rustyneko -- -D warnings

# Desktop unit tests and build
cargo test --locked -p rustyneko

# Headless tests and build (no GUI dependencies)
cargo test --locked -p rustyneko --no-default-features
cargo check --locked --no-default-features -p rustyneko
```

`#[ignore]` tests exist for live WeebCentral verification (run manually only when needed).

Unit tests redirect every default data and configuration path to
`%TEMP%\rustyneko-tests-<pid>` (`test_support.rs`). Do not point test-created
`App` instances back at the real profile: `App::new()` persists bookmarks while
it initialises, and doing so once wiped a developer's favorites.

### Disk usage

Cargo keeps one artifact directory per compiled unit
(`target/<profile>/build/<crate>/<hash>/out`) and never removes old hashes.
Repeatedly running the full matrix (GUI and headless `clippy`, `test`,
`check`, with and without `gui`) can grow `target/debug` past 10 GB. The dev
profile in `Cargo.toml` keeps debug info to line tables for this crate and
disables it for dependencies to limit growth. Reclaim the space with:

```powershell
cargo clean --profile dev
```

---

## 8. Adding a New Manga Connector

1. Add the variant to `Provider` (`native/src/provider.rs`) with strict HTTPS series and chapter URL validation.
2. Create `native/src/<source>.rs` containing typed network calls and side-effect-free HTML/JSON parsers (with anti-bot detection).
3. Wire the connector into:
   - `main.rs` (CLI `search`, `chapters`, `download`)
   - `headless.rs` + `headless.html` (UI selector + `search_manga`, `load_remote_chapters`, `download_chapter`)
   - `gui.rs` (search, chapter listing, download, per-provider delay)
   - `bookmark_import.rs` (`provider_from_legacy_id`, `legacy_series_url`) and `mihon.rs` (`detect_native_provider`, `resolve_backup_series`)

---

## 9. Known Technical Debt

- **Desktop module size**: `gui.rs` contains UI state, rendering, and worker
  dispatch. Keep behavior covered as those responsibilities are extracted.
- **Download pipeline**: Page transfer and archive publication share common
  helpers. Some connector-specific paths still duplicate orchestration.
