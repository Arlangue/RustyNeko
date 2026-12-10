#![cfg_attr(
    all(not(debug_assertions), feature = "gui", target_os = "windows"),
    windows_subsystem = "windows"
)]

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use reqwest::{header, Client, Url};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(feature = "gui")]
mod anilist;
mod archive;
mod bookmark_import;
#[cfg(feature = "gui")]
mod comic_info;
mod connector;
mod downloader;
#[cfg(feature = "gui")]
mod gui;
mod headless;
#[cfg(feature = "gui")]
mod locale;
mod logger;
mod mangadex;
mod mangadot;
mod mangapill;
mod media;
mod mihon;
mod provider;
use provider::Provider;
#[cfg(feature = "gui")]
mod reader;
mod storage;
#[cfg(test)]
mod test_support;
#[cfg(feature = "gui")]
mod theme;

const BASE: &str = "https://weebcentral.com";

#[derive(Debug, Parser)]
#[command(version, about = "RustyNeko native manga library and downloader")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the native desktop application.
    #[cfg(feature = "gui")]
    Ui,
    /// Open a local CBZ archive or chapter directory directly in the lightweight reader.
    #[cfg(feature = "gui")]
    Read { path: PathBuf },
    /// Run the local headless web dashboard and optional update scheduler.
    Headless {
        #[arg(long, default_value = "127.0.0.1:8765")]
        bind: SocketAddr,
    },
    /// Search a manga source by title.
    Search {
        query: String,
        #[arg(long, value_enum, default_value_t = Provider::WeebCentral)]
        provider: Provider,
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },
    /// List chapters from a source series URL.
    Chapters {
        series_url: String,
        #[arg(long, value_enum, default_value_t = Provider::WeebCentral)]
        provider: Provider,
        #[arg(short, long, default_value_t = 30)]
        limit: usize,
    },
    /// Download all page images from a source chapter URL into a directory.
    Download {
        chapter_url: String,
        output: PathBuf,
        #[arg(long, value_enum, default_value_t = Provider::WeebCentral)]
        provider: Provider,
        #[arg(long)]
        cbz: bool,
    },
    /// Inspect and list compatible series from a Mihon/Tachiyomi .tachibk backup.
    ImportTachibk { path: PathBuf },
}

fn client() -> Result<Client> {
    let mut headers = header::HeaderMap::new();
    headers.insert(
        header::REFERER,
        header::HeaderValue::from_static("https://weebcentral.com/"),
    );
    headers.insert("hx-request", header::HeaderValue::from_static("true"));
    Ok(Client::builder()
        .default_headers(headers)
        .user_agent(concat!(
            "Mozilla/5.0 (compatible; RustyNeko/",
            env!("CARGO_PKG_VERSION"),
            ")"
        ))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(90))
        .build()?)
}

async fn search(client: &Client, provider: Provider, query: &str, limit: usize) -> Result<()> {
    if limit == 0 {
        return Ok(());
    }
    if provider == Provider::MangaDex {
        let results = mangadex::search(client, query, limit).await?;
        for result in &results {
            println!("{}\thttps://mangadex.org/title/{}", result.title, result.id);
        }
        if results.is_empty() {
            println!("No MangaDex results.");
        }
        return Ok(());
    }
    if provider == Provider::MangaPill {
        let results = mangapill::search(client, query, limit).await?;
        for manga in &results {
            println!("{}\t{}", manga.title, manga.url);
        }
        if results.is_empty() {
            println!("No MangaPill results.");
        }
        return Ok(());
    }
    if provider == Provider::MangaDot {
        let results = mangadot::search(client, query, limit).await?;
        for manga in &results {
            println!("{}\t{}", manga.title, manga.url);
        }
        if results.is_empty() {
            println!("No MangaDot results.");
        }
        return Ok(());
    }
    let url = Url::parse_with_params(
        &format!("{BASE}/search/data"),
        &[
            ("text", query),
            ("sort", "Best Match"),
            ("order", "Ascending"),
            ("official", "Any"),
            ("display_mode", "Full Display"),
            ("limit", &limit.to_string()),
            ("offset", "0"),
        ],
    )?;
    let request = client
        .get(url.clone())
        .header("hx-current-url", format!("{BASE}/search"));
    let response = request.send().await?.error_for_status()?;
    let body = response.text().await?;
    let results = connector::parse_search_results(&body, &url)?;
    for result in results.iter().take(limit) {
        println!("{}\t{}", result.title, result.url);
    }
    if results.is_empty() {
        println!("No results (the WeebCentral page structure may have changed). Request: {url}");
    }
    Ok(())
}

async fn chapters(client: &Client, provider: Provider, series: &str, limit: usize) -> Result<()> {
    let series = Url::parse(series)?;
    let Some(series_id) = provider.series_id_from_url(&series) else {
        bail!("Invalid HTTPS series URL for {}", provider.label());
    };
    if limit == 0 {
        return Ok(());
    }
    if provider == Provider::MangaDex {
        let chapters = mangadex::list_chapters(client, &series_id, Some("en")).await?;
        for chapter in chapters.iter().take(limit) {
            println!(
                "{}\thttps://mangadex.org/chapter/{}",
                chapter.display_title(),
                chapter.id
            );
        }
        return Ok(());
    }
    if provider == Provider::MangaPill {
        let chapters = mangapill::list_chapters(client, series.as_str()).await?;
        for chapter in chapters.iter().take(limit) {
            println!("{}\t{}", chapter.title, chapter.url);
        }
        return Ok(());
    }
    if provider == Provider::MangaDot {
        let chapters = mangadot::list_chapters(client, series.as_str()).await?;
        for chapter in chapters.iter().take(limit) {
            println!("{}\t{}", chapter.title, chapter.url);
        }
        return Ok(());
    }
    let url = series.join(&format!("/series/{series_id}/full-chapter-list"))?;
    let response = client
        .get(url.clone())
        .header(header::REFERER, series.as_str())
        .header("hx-request", "true")
        .header("hx-current-url", series.as_str())
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;
    let chapters = connector::parse_chapters(&body, &url)?;
    for chapter in chapters.iter().take(limit) {
        println!("{}\t{}", chapter.title, chapter.url);
    }
    Ok(())
}

async fn download(
    client: &Client,
    provider: Provider,
    chapter: &str,
    output: &Path,
    cbz: bool,
) -> Result<()> {
    let url = Url::parse(chapter)?;
    let Some(chapter_id) = provider.chapter_id_from_url(&url) else {
        bail!("URL de chapitre HTTPS invalide pour {}", provider.label());
    };
    if provider == Provider::MangaDex {
        return download_mangadex(client, &chapter_id, output, cbz).await;
    }
    if provider == Provider::MangaPill {
        return download_mangapill(client, &url, &chapter_id, output, cbz).await;
    }
    if provider == Provider::MangaDot {
        return download_mangadot(client, &url, &chapter_id, output, cbz).await;
    }
    let mut image_url = url.clone();
    image_url
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid chapter URL"))?
        .pop_if_empty()
        .push("images");
    image_url.set_query(Some(
        "is_prev=False&current_page=1&reading_style=long_strip",
    ));
    let response = client
        .get(image_url)
        .header(header::REFERER, url.as_str())
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;
    let images = connector::parse_image_urls(&body, &url)?;
    download_connector_pages(
        client,
        &images,
        output,
        cbz,
        &chapter_id,
        &downloader::DownloadOptions {
            provider_label: "WeebCentral",
            referer: url.as_str(),
            user_agent: None,
            delay: Duration::from_millis(1_200),
            delay_first_page: false,
        },
        None,
    )
    .await
}

async fn download_mangadot(
    client: &Client,
    chapter_url: &Url,
    chapter_id: &str,
    output: &Path,
    cbz: bool,
) -> Result<()> {
    let pages = mangadot::page_urls(client, chapter_url.as_str()).await?;
    download_connector_pages(
        client,
        &pages,
        output,
        cbz,
        chapter_id,
        &downloader::DownloadOptions {
            provider_label: "MangaDot",
            referer: chapter_url.as_str(),
            user_agent: None,
            delay: provider_delay(Provider::MangaDot),
            delay_first_page: true,
        },
        None,
    )
    .await
}

async fn download_connector_pages(
    client: &Client,
    pages: &[Url],
    output: &Path,
    cbz: bool,
    chapter_id: &str,
    options: &downloader::DownloadOptions<'_>,
    mangadex_metadata: Option<&MangadexCliMetadata>,
) -> Result<()> {
    anyhow::ensure!(
        !pages.is_empty(),
        "{} returned no chapter pages",
        options.provider_label
    );
    let staging = if cbz {
        anyhow::ensure!(
            output.file_name().is_some(),
            "CBZ output needs a chapter name"
        );
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent).await?;
        Some(
            tempfile::Builder::new()
                .prefix(".rustyneko-pages-")
                .tempdir_in(parent)?,
        )
    } else {
        tokio::fs::create_dir_all(output).await?;
        None
    };
    let work_dir = staging.as_ref().map_or(output, tempfile::TempDir::path);
    downloader::download_pages(client, pages, work_dir, options, |done, total, path| {
        println!("{done}/{total} {}", path.display());
    })
    .await?;
    if cbz {
        let archive = archive::chapter_archive_path(output);
        archive::publish_cbz(work_dir, &archive, |target| {
            if let Some(meta) = mangadex_metadata {
                let comic_meta = archive::ComicMetadata {
                    volume: meta.volume.as_deref(),
                    number: meta.number.as_deref(),
                    translator: meta.translator.as_deref(),
                    language: meta.language.as_deref(),
                };
                archive::create_cbz_from_dir_with_metadata(
                    work_dir,
                    target,
                    &meta.series_title,
                    &meta.chapter_title,
                    Some(&comic_meta),
                )
            } else {
                archive::create_cbz_from_dir(work_dir, target, options.provider_label, chapter_id)
            }
        })?;
        println!("CBZ: {}", archive.display());
    } else if let Some(meta) = mangadex_metadata {
        let sidecar = serde_json::json!({
            "provider": "mangadex",
            "chapter_id": chapter_id,
            "scanlation_group_id": &meta.scanlation_group_id,
            "scanlation_group_name": &meta.translator,
            "credit": &meta.chapter_title,
        });
        tokio::fs::write(
            work_dir.join(".mangadex.json"),
            serde_json::to_vec_pretty(&sidecar)?,
        )
        .await?;
    }
    Ok(())
}

fn provider_delay(provider: Provider) -> Duration {
    Duration::from_millis(provider.default_request_delay_ms())
}

async fn download_mangapill(
    client: &Client,
    chapter_url: &Url,
    chapter_id: &str,
    output: &Path,
    cbz: bool,
) -> Result<()> {
    let pages = mangapill::page_urls(client, chapter_url.as_str()).await?;
    download_connector_pages(
        client,
        &pages,
        output,
        cbz,
        chapter_id,
        &downloader::DownloadOptions {
            provider_label: "MangaPill",
            referer: chapter_url.as_str(),
            user_agent: None,
            delay: provider_delay(Provider::MangaPill),
            delay_first_page: false,
        },
        None,
    )
    .await
}

struct MangadexCliMetadata {
    series_title: String,
    chapter_title: String,
    volume: Option<String>,
    number: Option<String>,
    translator: Option<String>,
    language: Option<String>,
    scanlation_group_id: Option<String>,
}

fn parse_mangadex_chapter_metadata(
    payload: &serde_json::Value,
    chapter_id: &str,
) -> MangadexCliMetadata {
    let data = payload.get("data");
    let attrs = data.and_then(|d| d.get("attributes"));
    let volume = attrs
        .and_then(|a| a.get("volume"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let number = attrs
        .and_then(|a| a.get("chapter"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let title = attrs
        .and_then(|a| a.get("title"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let language = attrs
        .and_then(|a| a.get("translatedLanguage"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);

    let relationships = data
        .and_then(|d| d.get("relationships"))
        .and_then(serde_json::Value::as_array);
    let mut scanlation_group_id = None;
    let mut translator = None;
    let mut series_title = None;

    if let Some(rels) = relationships {
        for rel in rels {
            let kind = rel.get("type").and_then(serde_json::Value::as_str);
            match kind {
                Some("scanlation_group") if scanlation_group_id.is_none() => {
                    scanlation_group_id = rel
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    translator = rel
                        .get("attributes")
                        .and_then(|a| a.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
                Some("manga") if series_title.is_none() => {
                    let titles = rel
                        .get("attributes")
                        .and_then(|a| a.get("title"))
                        .and_then(serde_json::Value::as_object);
                    series_title = titles
                        .and_then(|map| {
                            map.get("en")
                                .or_else(|| map.values().next())
                                .and_then(serde_json::Value::as_str)
                        })
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                }
                _ => {}
            }
        }
    }

    let base_title = match (number.as_deref(), title.as_deref()) {
        (Some(num), Some(t)) => format!("Chapter {num} · {t}"),
        (Some(num), None) => format!("Chapter {num}"),
        (None, Some(t)) => t.to_owned(),
        (None, None) => chapter_id.to_owned(),
    };
    let chapter_title = match (&translator, &scanlation_group_id) {
        (Some(name), _) => format!("{base_title} [{name}]"),
        (None, Some(id)) => format!("{base_title} [MangaDex group UUID: {id}]"),
        (None, None) => base_title,
    };

    MangadexCliMetadata {
        series_title: series_title.unwrap_or_else(|| "MangaDex".to_owned()),
        chapter_title,
        volume,
        number,
        translator,
        language,
        scanlation_group_id,
    }
}

async fn fetch_mangadex_chapter_metadata(
    client: &Client,
    chapter_id: &str,
) -> Option<MangadexCliMetadata> {
    let url = format!(
        "https://api.mangadex.org/chapter/{chapter_id}?includes[]=scanlation_group&includes[]=manga"
    );
    let response = client
        .get(url)
        .header(header::USER_AGENT, "RustyNeko/0.1 (native manga client)")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let payload = response.json::<serde_json::Value>().await.ok()?;
    Some(parse_mangadex_chapter_metadata(&payload, chapter_id))
}

async fn download_mangadex(
    client: &Client,
    chapter_id: &str,
    output: &Path,
    cbz: bool,
) -> Result<()> {
    let pages = mangadex::chapter_pages(client, chapter_id).await?;
    let meta = fetch_mangadex_chapter_metadata(client, chapter_id)
        .await
        .unwrap_or_else(|| MangadexCliMetadata {
            series_title: "MangaDex".to_owned(),
            chapter_title: chapter_id.to_owned(),
            volume: None,
            number: None,
            translator: None,
            language: None,
            scanlation_group_id: None,
        });
    download_connector_pages(
        client,
        &pages,
        output,
        cbz,
        chapter_id,
        &downloader::DownloadOptions {
            provider_label: Provider::MangaDex.label(),
            referer: "https://mangadex.org/",
            user_agent: Some("RustyNeko/0.1 (native manga client)"),
            delay: provider_delay(Provider::MangaDex),
            delay_first_page: true,
        },
        Some(&meta),
    )
    .await
}

fn main() -> Result<()> {
    let args = Args::parse();
    let command = args.command.unwrap_or({
        #[cfg(feature = "gui")]
        {
            Command::Ui
        }
        #[cfg(not(feature = "gui"))]
        {
            Command::Headless {
                bind: SocketAddr::from(([127, 0, 0, 1], 8765)),
            }
        }
    });
    let mode = match &command {
        #[cfg(feature = "gui")]
        Command::Ui => "ui",
        #[cfg(feature = "gui")]
        Command::Read { .. } => "read",
        Command::Headless { .. } => "headless",
        Command::Search { .. } => "search",
        Command::Chapters { .. } => "chapters",
        Command::Download { .. } => "download",
        Command::ImportTachibk { .. } => "import-tachibk",
    };
    logger::init(mode);
    archive::set_naming_template(std::env::var("RUSTYNEKO_NAMING_TEMPLATE").unwrap_or_default());
    match command {
        #[cfg(feature = "gui")]
        Command::Ui => {
            #[cfg(windows)]
            unsafe {
                // Keep the native desktop UI from leaving a black console
                // window behind while preserving console output for CLI modes.
                windows_sys::Win32::System::Console::FreeConsole();
            }
            gui::launch().map_err(|error| anyhow::anyhow!(error.to_string()))
        }
        #[cfg(feature = "gui")]
        Command::Read { path } => {
            #[cfg(windows)]
            unsafe {
                windows_sys::Win32::System::Console::FreeConsole();
            }
            gui::launch_reader(path).map_err(|error| anyhow::anyhow!(error.to_string()))
        }
        command => run_cli(command),
    }
}

#[tokio::main]
async fn run_cli(command: Command) -> Result<()> {
    let client = client()?;
    match command {
        #[cfg(feature = "gui")]
        Command::Ui | Command::Read { .. } => {
            unreachable!("desktop commands run on the main thread")
        }
        Command::Headless { bind } => {
            headless::serve_with_config(Some(bind), headless::HeadlessConfig::from_env()?).await?
        }
        Command::Search {
            query,
            provider,
            limit,
        } => {
            tokio::time::sleep(provider_delay(provider)).await;
            search(&client, provider, &query, limit).await?
        }
        Command::Chapters {
            series_url,
            provider,
            limit,
        } => {
            tokio::time::sleep(provider_delay(provider)).await;
            chapters(&client, provider, &series_url, limit).await?
        }
        Command::Download {
            chapter_url,
            output,
            provider,
            cbz,
        } => {
            tokio::time::sleep(provider_delay(provider)).await;
            download(&client, provider, &chapter_url, &output, cbz).await?
        }
        Command::ImportTachibk { path } => {
            let bytes = tokio::fs::read(&path)
                .await
                .with_context(|| format!("read {}", path.display()))?;
            let report = mihon::parse_tachibk_backup(&bytes)?;
            println!(
                "Supported by RustyNeko: {}, Duplicates: {}, Unsupported: {}",
                report.bookmarks.len(),
                report.duplicates,
                report.unsupported
            );
            for item in &report.bookmarks {
                println!("[{}]\t{}\t{}", item.provider.label(), item.title, item.url);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read};

    const PAGE: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    async fn page_server() -> (Url, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let app = axum::Router::new().route(
            "/page.png",
            axum::routing::get(|| async { ([("content-type", "image/png")], PAGE) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, server)
    }

    fn test_download_options(provider: Provider) -> downloader::DownloadOptions<'static> {
        downloader::DownloadOptions {
            provider_label: provider.label(),
            referer: "",
            user_agent: None,
            delay: Duration::ZERO,
            delay_first_page: false,
        }
    }

    #[tokio::test]
    async fn cli_cbz_isolates_pages_and_preserves_a_previous_archive_on_failure() {
        let (base, server) = page_server().await;
        let library = tempfile::tempdir().unwrap();
        let output = library.path().join("Chapter 1.5");
        fs::create_dir(&output).unwrap();
        fs::write(output.join("001.png"), b"old first page").unwrap();
        fs::write(output.join("002.jpg"), b"unrelated page").unwrap();
        let target = archive::chapter_archive_path(&output);
        let client = Client::builder().no_proxy().build().unwrap();
        let page = base.join("page.png").unwrap();
        let meta = MangadexCliMetadata {
            series_title: "Manga".to_owned(),
            chapter_title: "Chapter 1.5 [Neko Scans]".to_owned(),
            volume: Some("2".to_owned()),
            number: Some("1.5".to_owned()),
            translator: Some("Neko Scans".to_owned()),
            language: Some("en".to_owned()),
            scanlation_group_id: Some("group-id".to_owned()),
        };
        let options = test_download_options(Provider::MangaDex);
        download_connector_pages(
            &client,
            std::slice::from_ref(&page),
            &output,
            true,
            "chapter-id",
            &options,
            Some(&meta),
        )
        .await
        .unwrap();
        let previous = fs::read(&target).unwrap();
        let mut cbz = zip::ZipArchive::new(std::io::Cursor::new(&previous)).unwrap();
        assert_eq!(cbz.len(), 2);
        let mut archived = Vec::new();
        cbz.by_name("001.png")
            .unwrap()
            .read_to_end(&mut archived)
            .unwrap();
        assert_eq!(archived, PAGE);
        let mut xml = String::new();
        cbz.by_name("ComicInfo.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        for field in [
            "<Volume>2</Volume>",
            "<Number>1.5</Number>",
            "<Translator>Neko Scans</Translator>",
            "<Notes>Translated language: en</Notes>",
        ] {
            assert!(xml.contains(field), "{xml}");
        }
        let result = download_connector_pages(
            &client,
            &[page.clone(), base.join("missing.png").unwrap()],
            &output,
            true,
            "chapter-id",
            &options,
            Some(&meta),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), previous);
        assert_eq!(fs::read(output.join("001.png")).unwrap(), b"old first page");
        assert_eq!(fs::read(output.join("002.jpg")).unwrap(), b"unrelated page");
        assert_eq!(fs::read_dir(&output).unwrap().count(), 2);
        assert_eq!(fs::read_dir(library.path()).unwrap().count(), 2);

        let folder = library.path().join("Folder mode");
        download_connector_pages(
            &client,
            &[page],
            &folder,
            false,
            "chapter-id",
            &options,
            Some(&meta),
        )
        .await
        .unwrap();
        let sidecar: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join(".mangadex.json")).unwrap()).unwrap();
        assert_eq!(sidecar["scanlation_group_id"], "group-id");
        assert_eq!(sidecar["scanlation_group_name"], "Neko Scans");
        server.abort();
    }

    #[tokio::test]
    async fn cli_cbz_accepts_a_single_component_relative_path() {
        let (base, server) = page_server().await;
        let target = tempfile::Builder::new()
            .prefix("rustyneko-cli-test-")
            .suffix(".cbz")
            .tempfile_in(".")
            .unwrap()
            .into_temp_path();
        let output = Path::new(target.file_stem().unwrap());
        let client = Client::builder().no_proxy().build().unwrap();
        download_connector_pages(
            &client,
            &[base.join("page.png").unwrap()],
            output,
            true,
            "chapter-id",
            &test_download_options(Provider::WeebCentral),
            None,
        )
        .await
        .unwrap();
        let cbz = zip::ZipArchive::new(fs::File::open(&target).unwrap()).unwrap();
        assert_eq!(cbz.len(), 2);
        assert!(!output.exists());
        server.abort();
    }

    #[test]
    fn parses_mangadex_chapter_metadata_with_scanlation_credit() {
        let payload = serde_json::json!({
            "data": {
                "attributes": {
                    "volume": "2",
                    "chapter": "14",
                    "title": "The Awakening",
                    "translatedLanguage": "en"
                },
                "relationships": [
                    {
                        "id": "group-uuid-123",
                        "type": "scanlation_group",
                        "attributes": { "name": "Neko Scans" }
                    },
                    {
                        "id": "manga-uuid-456",
                        "type": "manga",
                        "attributes": { "title": { "en": "Rusty Neko" } }
                    }
                ]
            }
        });
        let meta = parse_mangadex_chapter_metadata(&payload, "chap-uuid");
        assert_eq!(meta.series_title, "Rusty Neko");
        assert_eq!(
            meta.chapter_title,
            "Chapter 14 · The Awakening [Neko Scans]"
        );
        assert_eq!(meta.volume.as_deref(), Some("2"));
        assert_eq!(meta.number.as_deref(), Some("14"));
        assert_eq!(meta.translator.as_deref(), Some("Neko Scans"));
        assert_eq!(meta.language.as_deref(), Some("en"));
        assert_eq!(meta.scanlation_group_id.as_deref(), Some("group-uuid-123"));
    }
}
