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

The desktop, CLI, and server share five manga connectors: WeebCentral,
MangaDex, MangaPill, Kagane, and MangaDot. The port retains compatibility with
supported HakuNeko bookmarks, Mihon backups, and existing chapter archives.

- [Desktop and CLI commands](README.md)
- [Agent controls and source map](AGENT.md)
- [Docker deployment](docs/DOCKER.md)
