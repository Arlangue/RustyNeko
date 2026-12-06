# RustyNeko

RustyNeko is a native Rust rewrite of the manga library manager and downloader
inspired by **[HakuNeko](https://github.com/manga-download/hakuneko)**.
WeebCentral is the default connector. MangaDex, MangaPill, Kagane, and MangaDot
are also available in the desktop app, NAS server, and CLI. The project focuses
on manga.

## Inspiration & Credits

- **[HakuNeko](https://github.com/manga-download/hakuneko)**: Original project whose philosophy RustyNeko carries forward (library bookmarks, new chapter tracking, CBZ export, `hakuneko.bookmarks` import, and folder layout).
- **[HaruNeko](https://github.com/manga-download/haruneko)**: Reference for connector selectors (notably MangaPill).
- **License**: Released into the public domain under the **[Unlicense](UNLICENSE)**, in the same spirit as HakuNeko and HaruNeko.

## Desktop Application

```powershell
cargo run -p rustyneko -- ui
cargo run -p rustyneko -- read "mangas/GALAXIAS/Chapter 1.cbz"
```

- **Library** — Switch the search field between **Favorites** and
  **Connectors**. Favorites filter as you type. In **Connectors**, select a
  source and press Enter or click **Search**.
- **Dashboard** — Browse popular titles in the WeebCentral and MangaDex
  carousels. Each carousel has its own refresh button and cached results.
- **Chapters** — The sort button cycles through connector order, reverse
  connector order, A–Z, and Z–A. The list shows publication dates from
  WeebCentral and MangaDex and the date added on MangaDot when available.
  Desktop MangaDex chapters are filtered to English, with scanlation group
  names shown in the list and saved in CBZ metadata.
- **Settings and reader** — Choose French or English in **Settings**, set a
  download folder, and manage themes. The desktop reader opens both CBZ archives
  and folders of downloaded pages.

On Windows, close RustyNeko before rebuilding the release executable after a
source update. Run these commands to build and launch the new version.

```powershell
cargo build --locked --release -p rustyneko
.\target\release\rustyneko.exe ui
```

Both desktop and NAS downloads organize files per series:
`mangas/GALAXIAS/Chapter 35.cbz`. When CBZ export is enabled, pages are staged
outside the library before publishing the archive. When CBZ export is disabled,
pages remain in the `Chapter 35/` folder. Existing HakuNeko archives in that
layout are recognized automatically, as well as older RustyNeko downloads
stored by chapter ID. CLI downloads write to the explicit path passed as an
argument.

The MangaPill connector uses selectors from the
[HaruNeko connector](https://github.com/manga-download/haruneko/blob/master/web/src/engine/websites/MangaPill.ts),
published under the Unlicense. Search queries the first catalog page.

```powershell
cargo run -p rustyneko -- search "One Piece"
cargo run -p rustyneko -- search "Fullmetal Alchemist" --provider mangadex
cargo run -p rustyneko -- chapters https://mangadex.org/title/<uuid> --provider mangadex
cargo run -p rustyneko -- mihon-repo --query MangaDex
cargo run -p rustyneko -- import-tachibk path/to/backup.tachibk
```

## NAS / Headless Server

```powershell
cargo run --no-default-features -p rustyneko -- headless --bind 127.0.0.1:8765
```

The web dashboard lets you add or remove followed manga, trigger update checks,
and inspect download activity. In **Admin**, view service health and the active
configuration, choose French or English, import `hakuneko.bookmarks` and Mihon
`.tachibk` backups, or check source compatibility against the Keiyoushi extension
catalog (`index.pb`). For Synology and Docker setup, see
[docs/SYNOLOGY_DOCKER.md](docs/SYNOLOGY_DOCKER.md).

The service binds to `127.0.0.1` by default. Inside a container, use
`--bind 0.0.0.0:8765` behind an appropriate network and reverse proxy.

## Package Name

Both the Cargo package and binary are named `rustyneko`. The application data
directory is also named `RustyNeko`.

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
