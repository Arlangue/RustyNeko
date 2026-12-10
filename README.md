# RustyNeko

<img src="docs/rustyneko-logo.png" alt="RustyNeko logo" width="160">

[![Download Latest Build](https://img.shields.io/badge/Download_Latest_Build-Latest_Release-EA580C?style=for-the-badge&logo=github&logoColor=white)](https://github.com/Arlangue/RustyNeko/releases/latest)

RustyNeko is a native Rust rewrite of the manga library manager and downloader
inspired by **[HakuNeko](https://github.com/manga-download/hakuneko)**.
The desktop app, CLI, and headless server share four manga connectors.
WeebCentral is the default, with MangaDex, MangaPill, and MangaDot also
available. **Agents can control RustyNeko** through the CLI or the headless
HTTP API.

## Inspiration & Credits

- **[HakuNeko](https://github.com/manga-download/hakuneko)**: Original project whose philosophy RustyNeko carries forward (library bookmarks, new chapter tracking, CBZ export, `hakuneko.bookmarks` import, and folder layout).
- **[HaruNeko](https://github.com/manga-download/haruneko)**: Reference for connector selectors (notably MangaPill).
- **License**: Released into the public domain under the **[Unlicense](UNLICENSE)**, in the same spirit as HakuNeko and HaruNeko.

## Desktop Application

The [Latest Release](https://github.com/Arlangue/RustyNeko/releases/latest)
publishes the Windows and Linux x86-64 desktop builds, a Linux x86-64 headless
build, and a Linux AMD64 offline Docker archive. The multi-architecture
(AMD64/ARM64) container image is also published to
`ghcr.io/arlangue/rustyneko`. GitHub Actions refreshes these files after a
successful build on `main`.

```powershell
cargo run -p rustyneko -- ui
cargo run -p rustyneko -- read "mangas/20th Century Boys/Chapter 1.cbz"
```

- **Library** — Switch the search field between **Favorites** and
  **Connectors**. Favorites filter as you type. In **Connectors**, select a
  source and press Enter or click **Search**.
- **Dashboard** — Browse popular titles in the WeebCentral and MangaDex
  carousels. Each carousel has its own refresh button and cached results.
- **Chapters** — The sort button cycles through connector order, reverse
  connector order, A–Z, and Z–A. The list shows publication dates from
  WeebCentral and MangaDex and the date added on MangaDot when available.
  MangaDex chapters default to English. Choose another available filter in
  Settings. Scanlation group names appear in the chapter list and CBZ metadata.
- **Settings and reader** — English is the default, with French available in
  **Settings**. Choose a download folder and manage themes. RustyNeko is the
  default theme. The desktop reader opens both CBZ archives and folders of
  downloaded pages.
- **Update checks** — The desktop checks favorites every 60 minutes by default.
  Windows and Linux can show desktop notifications. On Linux this requires
  [`notify-send`](https://manpages.debian.org/trixie/libnotify-bin/notify-send.1.en.html)
  and a desktop notification service. Enable **Automatically download new
  chapters** in **Settings** to queue pending chapters immediately and pick up
  future updates during checks.

On Windows, close RustyNeko before rebuilding the release executable after a
source update. Run these commands to build and launch the new version.

```powershell
cargo build --locked --release -p rustyneko
.\target\release\rustyneko.exe ui
```

On Windows, the desktop app starts with OpenGL (Glow) to reduce idle memory.
Set `RUSTYNEKO_RENDERER=wgpu` to try WGPU first when troubleshooting graphics.

Windows downloads from GitHub can trigger a SmartScreen prompt while the file
or publisher builds reputation. For maintainers with a Windows-trusted
code-signing PFX, set the GitHub Actions secrets `WINDOWS_CODESIGN_PFX` (the
base64-encoded PFX) and `WINDOWS_CODESIGN_PASSWORD`. The workflow signs and
verifies the timestamped executable before uploading it. If the PFX secret is
absent, the workflow reports that the executable is published unsigned.
[Microsoft's SmartScreen reputation guide](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation)
explains when signed releases can still show a prompt.

Both desktop and headless downloads organize files per series:
`mangas/Made in Abyss/Chapter 35.cbz`. When CBZ export is enabled, pages are staged
outside the library before publishing the archive. When CBZ export is disabled,
pages remain in the `Chapter 35/` folder. Existing HakuNeko archives in that
layout are recognized automatically, as well as older RustyNeko downloads
stored by chapter ID.

## CLI

The CLI searches sources, lists chapters, downloads a chapter, and inspects
compatible Mihon backup entries. The CLI's MangaDex chapter list uses English.
For downloads, pass a chapter URL and an output path. By default the CLI
writes pages to that folder. With `--cbz`, it stages the chapter's pages
separately and publishes a verified archive next to the named folder. For
example, `Chapter-12` produces `Chapter-12.cbz` and leaves any existing
`Chapter-12` folder intact.

The MangaPill connector uses selectors from the
[HaruNeko connector](https://github.com/manga-download/haruneko/blob/master/web/src/engine/websites/MangaPill.ts),
published under the Unlicense. Search queries the first catalog page.

```powershell
cargo run -p rustyneko -- search "20th Century Boys"
cargo run -p rustyneko -- search "Made in Abyss" --provider mangadex
cargo run -p rustyneko -- search "JoJo's Bizarre Adventure Part 7: Steel Ball Run"
cargo run -p rustyneko -- chapters https://mangadex.org/title/<uuid> --provider mangadex
cargo run -p rustyneko -- import-tachibk path/to/backup.tachibk
```

## Docker and Headless Server

The Docker image runs the headless service on hosts that support Linux
containers, including Linux servers and Docker Desktop on Windows or macOS. The
published image is multi-architecture (AMD64 and ARM64). Add
`RUSTYNEKO_IMAGE=ghcr.io/arlangue/rustyneko:latest` to `.env`, then pull and run
it without a local build:

```sh
docker compose pull
docker compose up -d --no-build
```

Build from source instead with `docker compose up -d --build`.

On Linux, create and own the host folders first (`mkdir -p config downloads`,
then `sudo chown -R 10001:10001 config downloads`) so the container user can
write bookmarks and downloads. The service refuses to start when `/config`,
`/downloads` or the staging folder is not writable and prints the exact
`chown`/`PUID`/`PGID` fix instead of silently losing data.

Open the dashboard at `http://127.0.0.1:8765`. For persistent folders and
deployment settings, see the [Docker guide](docs/DOCKER.md).

To run the same headless server directly from source, use Cargo.

```powershell
cargo run --no-default-features -p rustyneko -- headless --bind 127.0.0.1:8765
```

The web dashboard lets you add or remove followed manga, trigger update checks,
and inspect download activity. Select **↻** on a followed manga to check that
series for new chapters. MangaDex chapter listings default to English, with a
configurable chapter-language filter. In **Admin**, view service health and the active
configuration, switch the interface between French and English, or import
`hakuneko.bookmarks`, RustyNeko `bookmarks.json`, and Mihon `.tachibk` backups.
The dashboard starts in French; the footer shows the version and build date.

Docker checks favorites every 6 hours by default, with an initial check about
10 seconds after startup, and shows updates in the dashboard and API. Automatic downloads
are off by default in both desktop and headless mode. Set
`RUSTYNEKO_AUTO_DOWNLOAD=true` to enable them initially in Docker or change the
server's saved setting in **Admin**.
The published port stays on loopback unless `HOST_BIND_ADDRESS` is changed; set
`RUSTYNEKO_AUTH_TOKEN` before exposing the dashboard to another machine.

The service binds to `127.0.0.1` by default. Inside a container, use
`--bind 0.0.0.0:8765` behind an appropriate network and reverse proxy.

## Agent control

Agents with terminal access can use `search`, `chapters`, and `download`
without opening the desktop app. Agents with HTTP access to a headless instance
can search connectors, manage bookmarks, check for updates, and inspect
download activity and the local library. For structured results, use the JSON
API.

```sh
curl -fsS http://127.0.0.1:8765/api/health
curl -fsS 'http://127.0.0.1:8765/api/search?q=One%20Piece&provider=weebcentral'
```

See the [agent guide](AGENTS.md#3-operating-rustyneko-from-an-agent) for available
operations and their effects.

## Package Name

Both the Cargo package and binary are named `rustyneko`. The application uses
the platform's `RustyNeko` profile directories by default. A `userdata` folder
next to the executable selects a portable profile. Docker stores its profile
under `/config`.

## Verification

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -p rustyneko -- -D warnings
cargo clippy --locked --all-targets --no-default-features -p rustyneko -- -D warnings
cargo test --locked -p rustyneko
cargo test --locked -p rustyneko --no-default-features
cargo check --locked --no-default-features -p rustyneko
```

The following live check queries WeebCentral and downloads a GALAXIAS chapter
into a temporary library. It verifies desktop engine progress, CBZ-only
publication, and reader page decoding.

```powershell
cargo test --locked -p rustyneko desktop_download_reports_each_page_and_only_publishes_the_cbz -- --ignored --nocapture
```
