# RustyNeko's native port

RustyNeko is a Rust rewrite inspired by HakuNeko. The Cargo workspace lives at
the repository root and the application crate lives in `native/`. Release
builds use thin LTO, one codegen unit, and stripped symbols.

The binary supports the desktop app and local reader with the default `gui`
feature. The same crate builds the CLI and the headless HTTP service with
`--no-default-features`. The container uses that headless build.

| Interface | Role |
| --- | --- |
| Desktop | Favorites, connector search, chapter dates and sorting, downloads, CBZ reader, and themes |
| CLI | Agent and script access to searches, chapter listings, and downloads |
| Headless HTTP service | Web dashboard, JSON API, update scheduling, and optional automatic downloads |

The desktop, CLI, and server share four manga connectors. WeebCentral is the
default, alongside MangaDex, MangaPill, and MangaDot. The MangaDex chapter
filter defaults to English in all three interfaces. Desktop and headless
users can change that filter in their settings. The port retains compatibility
with supported HakuNeko bookmarks, Mihon backups, and existing chapter archives.

The desktop and headless server organize chapter downloads under the chosen
library root. In the CLI, `download --cbz` publishes an archive beside the
explicit output folder and leaves any existing folder contents intact.

- [Desktop and CLI commands](README.md)
- [Agent controls and source map](AGENTS.md)
- [Docker deployment](docs/DOCKER.md)
- [Published builds](https://github.com/Arlangue/RustyNeko/releases/latest)
