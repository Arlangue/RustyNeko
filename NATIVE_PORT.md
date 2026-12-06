# RustyNeko

The upstream HakuNeko repository contains an Electron shell, a Polymer UI and a
large JavaScript connector catalogue. RustyNeko is the native Rust replacement
being built alongside that reference implementation; its site-specific manga
connectors are ported deliberately instead of carrying the Electron runtime.

## First migration slice

`native/` is a native Rust desktop app for manga only, with WeebCentral as the
primary connector and MangaDex as a second supported source. Release builds use thin LTO, a single codegen unit and stripped
symbols. The `ui` command opens a dark interface with title search,
persistent series bookmarks, chapter lists, CBZ export, a configurable output
directory and a dashboard action that checks followed series for new chapters.
Requests are sequential and use a configurable delay to reduce load on the site.

```text
cargo run -p rustyneko -- ui
cargo run -p rustyneko -- search "One Piece"
cargo run -p rustyneko -- chapters https://weebcentral.com/series/...
cargo run -p rustyneko -- download https://weebcentral.com/chapters/... ./downloads/chapter --cbz
cargo run -p rustyneko -- search "Fullmetal Alchemist" --provider mangadex
cargo run -p rustyneko -- chapters https://mangadex.org/title/<uuid> --provider mangadex
```

## Suggested migration sequence

1. Add resume support and page-level download progress, with continued live
   verification of WeebCentral's changing image responses.
2. Refine the reader and release packaging for Windows, Linux, and macOS.
3. Add more manga connectors incrementally; anime sites are out of scope.

Browser verification challenges currently stop the request and are not bypassed.
The legacy Electron application remains in the repository during migration.
