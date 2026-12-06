//! Kagane API connector.
//!
//! The request and chapter shapes follow Keiyoushi's Kagane extension. This
//! module only discovers manga, lists chapters and resolves reader image URLs;
//! callers remain responsible for pacing requests and downloading bytes.

use anyhow::{bail, ensure, Context, Result};
use reqwest::{header, Client, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const BASE: &str = "https://kagane.moe";
const ALLOWED_HOSTS: &[&str] = &["kagane.moe", "kagane.org", "kagane.net", "kagane.cx"];
const SEARCH_PAGE_SIZE: usize = 35;
const MIN_REQUEST_INTERVAL: Duration = Duration::from_secs(20);

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Manga {
    /// Stable Kagane series UUID.
    pub id: String,
    pub title: String,
    /// Kagane's browser-style series URL.
    pub url: Url,
    pub cover_url: Option<Url>,
}

#[derive(Clone, Debug)]
pub struct Chapter {
    /// Stable Kagane book UUID.
    pub id: String,
    pub title: String,
    pub url: Url,
}

/// Search Kagane's series index. Search results are paged in batches of 35.
#[allow(dead_code)]
pub async fn search(client: &Client, query: &str, limit: usize) -> Result<Vec<Manga>> {
    search_with_delay(client, query, limit, MIN_REQUEST_INTERVAL).await
}

pub async fn search_with_delay(
    client: &Client,
    query: &str,
    limit: usize,
    request_delay: Duration,
) -> Result<Vec<Manga>> {
    let request_delay = request_delay.max(MIN_REQUEST_INTERVAL);
    let query = query.trim();
    ensure!(!query.is_empty(), "Kagane search query is empty");
    ensure!(query.len() <= 200, "Kagane search query is too long");
    if limit == 0 {
        return Ok(Vec::new());
    }

    let origin = Url::parse(BASE)?;
    let endpoint = api_endpoint(&origin, "search/series")?;
    let body = search_request_body(query);
    let mut mangas = Vec::new();
    let page_count = limit.div_ceil(SEARCH_PAGE_SIZE);
    for page in 0..page_count {
        let mut url = endpoint.clone();
        url.query_pairs_mut()
            .append_pair("page", &page.to_string())
            .append_pair("size", &SEARCH_PAGE_SIZE.to_string());
        let dto: SearchDto = post_json(client, url, &origin, &body, None, request_delay).await?;
        let done = dto.last || dto.content.is_empty();
        append_search_results(dto, &origin, limit, &mut mangas)?;
        if done || mangas.len() >= limit {
            break;
        }
    }
    Ok(mangas)
}

fn append_search_results(
    dto: SearchDto,
    origin: &Url,
    limit: usize,
    mangas: &mut Vec<Manga>,
) -> Result<()> {
    for result in dto.content {
        if mangas.len() >= limit {
            break;
        }
        let title = result.title.trim();
        if title.is_empty() {
            continue;
        }
        let id =
            validate_uuid(&result.id).context("invalid Kagane series id in search response")?;
        let url = series_url(origin, &id)?;
        let cover_url = result
            .cover_image
            .as_deref()
            .filter(|value| !value.is_empty())
            .and_then(|image_id| image_endpoint(origin, image_id).ok());
        mangas.push(Manga {
            id,
            title: title.to_owned(),
            url,
            cover_url,
        });
    }
    Ok(())
}

/// Load the compact book index for one Kagane series.
#[allow(dead_code)]
pub async fn list_chapters(client: &Client, manga_url: &str) -> Result<Vec<Chapter>> {
    list_chapters_with_delay(client, manga_url, MIN_REQUEST_INTERVAL).await
}

pub async fn list_chapters_with_delay(
    client: &Client,
    manga_url: &str,
    request_delay: Duration,
) -> Result<Vec<Chapter>> {
    let request_delay = request_delay.max(MIN_REQUEST_INTERVAL);
    let manga_url = validate_series_url(manga_url)?;
    let series_id = series_id_from_url(&manga_url).context("Kagane series URL has no UUID")?;
    let origin = origin_for(&manga_url)?;
    let endpoint = api_endpoint(&origin, &format!("series/{series_id}/books/index"))?;
    let mut url = endpoint;
    url.query_pairs_mut().append_pair("fields", "List");
    let index: BookIndexDto = get_json(client, url, &origin, request_delay).await?;
    parse_book_index(index, &origin, &series_id)
}

/// Resolve the Kagane integrity token and read challenge into page image URLs.
/// Image requests must include `Origin: https://<Kagane mirror>`; this module
/// returns URLs only, so the downloader should supply that header when fetching.
#[allow(dead_code)]
pub async fn page_urls(client: &Client, chapter_url: &str) -> Result<Vec<Url>> {
    page_urls_with_delay(client, chapter_url, MIN_REQUEST_INTERVAL).await
}

pub async fn page_urls_with_delay(
    client: &Client,
    chapter_url: &str,
    request_delay: Duration,
) -> Result<Vec<Url>> {
    let request_delay = request_delay.max(MIN_REQUEST_INTERVAL);
    let chapter_url = validate_chapter_url(chapter_url)?;
    let chapter_id = chapter_id_from_url(&chapter_url).context("Kagane chapter URL has no UUID")?;
    let origin = origin_for(&chapter_url)?;

    let integrity_url = origin.join("/api/integrity")?;
    let integrity: IntegrityDto = post_json(
        client,
        integrity_url,
        &origin,
        &json!({}),
        None,
        request_delay,
    )
    .await?;
    ensure!(
        !integrity.token.is_empty(),
        "Kagane returned an empty integrity token"
    );

    let challenge_url = api_endpoint(&origin, &format!("books/{chapter_id}"))?;
    let mut challenge_url = challenge_url;
    challenge_url
        .query_pairs_mut()
        .append_pair("intent", "Read");
    let challenge: ChallengeDto = post_json(
        client,
        challenge_url,
        &origin,
        &json!({}),
        Some(("x-integrity-token", integrity.token.as_str())),
        request_delay,
    )
    .await?;
    parse_page_urls(&challenge, &chapter_id)
}

/// Extract a UUID from `/series/<uuid>` or `/series/<slug>-<uuid>` URLs.
pub fn series_id_from_url(url: &Url) -> Option<String> {
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.first().copied()? != "series" {
        return None;
    }
    trailing_uuid(segments.get(1).copied()?).map(str::to_ascii_lowercase)
}

/// Extract the book UUID from a Kagane `/series/.../reader/<uuid>` URL.
pub fn chapter_id_from_url(url: &Url) -> Option<String> {
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() != 4 || segments[0] != "series" || segments[2] != "reader" {
        return None;
    }
    validate_uuid(segments[3]).ok()
}

fn validate_series_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("parse Kagane series URL")?;
    validate_site_url(&url)?;
    ensure!(
        series_id_from_url(&url).is_some(),
        "expected a Kagane /series/<uuid> or /series/<slug>-<uuid> URL"
    );
    Ok(url)
}

fn validate_chapter_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("parse Kagane chapter URL")?;
    validate_site_url(&url)?;
    ensure!(
        chapter_id_from_url(&url).is_some(),
        "expected a Kagane /series/<uuid>/reader/<uuid> URL"
    );
    Ok(url)
}

fn validate_site_url(url: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| ALLOWED_HOSTS.contains(&host))
            && url.username().is_empty()
            && url.password().is_none(),
        "expected an HTTPS URL on a supported Kagane mirror"
    );
    Ok(())
}

fn origin_for(url: &Url) -> Result<Url> {
    validate_site_url(url)?;
    let host = url.host_str().context("Kagane URL has no host")?;
    Url::parse(&format!("https://{host}/")).context("build Kagane mirror origin")
}

fn api_endpoint(origin: &Url, path: &str) -> Result<Url> {
    validate_site_url(origin)?;
    origin
        .join(&format!("/api/v2/{path}"))
        .context("build Kagane API URL")
}

fn image_endpoint(origin: &Url, image_id: &str) -> Result<Url> {
    validate_site_url(origin)?;
    ensure!(
        !image_id.is_empty()
            && image_id.len() <= 200
            && image_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "Kagane returned an invalid cover image id"
    );
    let mut url = api_endpoint(origin, "image")?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Kagane API URL cannot be a base"))?
        .pop_if_empty()
        .push(image_id);
    Ok(url)
}

fn series_url(origin: &Url, series_id: &str) -> Result<Url> {
    validate_site_url(origin)?;
    origin
        .join(&format!("/series/{series_id}"))
        .context("build Kagane series URL")
}

fn validate_uuid(raw: &str) -> Result<String> {
    ensure!(is_uuid(raw), "expected a Kagane UUID");
    Ok(raw.to_ascii_lowercase())
}

fn trailing_uuid(value: &str) -> Option<&str> {
    let candidate = value.get(value.len().checked_sub(36)?..)?;
    if is_uuid(candidate) {
        Some(candidate)
    } else {
        None
    }
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn search_request_body(query: &str) -> Value {
    json!({
        "title": query,
        "source_type": ["Official", "Unofficial", "Mixed"],
        // The Keiyoushi "all" source instance delegates this to its language
        // variant. RustyNeko currently searches English chapter entries.
        "content_lang": ["en"],
    })
}

async fn get_json<T: for<'de> Deserialize<'de>>(
    client: &Client,
    url: Url,
    origin: &Url,
    request_delay: Duration,
) -> Result<T> {
    ensure_api_origin(&url, origin)?;
    tokio::time::sleep(request_delay).await;
    let response = client
        .get(url)
        .header(header::REFERER, origin.as_str())
        .header(header::ORIGIN, origin.origin().ascii_serialization())
        .header("x-requested-with", "XMLHttpRequest")
        .send()
        .await
        .context("request Kagane API")?;
    decode_api_response(response, origin).await
}

async fn post_json<T: for<'de> Deserialize<'de>>(
    client: &Client,
    url: Url,
    origin: &Url,
    body: &Value,
    extra_header: Option<(&'static str, &str)>,
    request_delay: Duration,
) -> Result<T> {
    ensure_api_origin(&url, origin)?;
    let mut request = client
        .post(url)
        .header(header::REFERER, origin.as_str())
        .header(header::ORIGIN, origin.origin().ascii_serialization())
        .header("x-requested-with", "XMLHttpRequest")
        .json(body);
    if let Some((name, value)) = extra_header {
        request = request.header(name, value);
    }
    tokio::time::sleep(request_delay).await;
    let response = request.send().await.context("request Kagane API")?;
    decode_api_response(response, origin).await
}

async fn decode_api_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    origin: &Url,
) -> Result<T> {
    ensure_api_origin(response.url(), origin)?;
    let status = response.status();
    let bytes = response.bytes().await.context("read Kagane API response")?;
    ensure_not_html(&bytes)?;
    ensure!(status.is_success(), "Kagane API returned HTTP {status}");
    parse_json(&bytes)
}

fn ensure_api_origin(url: &Url, origin: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "https" && url.host_str() == origin.host_str(),
        "refusing an API request outside the selected Kagane mirror"
    );
    Ok(())
}

fn ensure_not_html(bytes: &[u8]) -> Result<()> {
    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|first| first == b'<')
    {
        bail!("Kagane returned HTML instead of JSON (the site may require browser verification)");
    }
    Ok(())
}

fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T> {
    ensure_not_html(bytes)?;
    serde_json::from_slice(bytes).context("parse Kagane JSON response")
}

fn parse_book_index(dto: BookIndexDto, origin: &Url, series_id: &str) -> Result<Vec<Chapter>> {
    ensure!(
        dto.count == dto.books.len(),
        "Kagane returned an incomplete chapter index"
    );
    if dto.count == 0 {
        return Ok(Vec::new());
    }

    let field_indexes = dto
        .fields
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect::<HashMap<_, _>>();
    let index_of = |name: &str| {
        field_indexes
            .get(name)
            .copied()
            .with_context(|| format!("Kagane book index has no `{name}` column"))
    };
    let id_index = index_of("book_id")?;
    let title_index = index_of("title")?;
    let number_index = index_of("sort_no")?;
    let chapter_no_index = index_of("chapter_no")?;
    let volume_no_index = index_of("volume_no")?;
    let series_id = validate_uuid(series_id)?;
    let mut chapters = Vec::with_capacity(dto.books.len());
    let mut seen = HashSet::new();

    for row in dto.books {
        let id = value_string(&row, id_index, "book_id")?;
        let id = validate_uuid(&id).context("invalid Kagane book UUID in index")?;
        if !seen.insert(id.clone()) {
            continue;
        }
        let title = value_optional_string(&row, title_index).unwrap_or_default();
        let chapter_no = value_optional_string(&row, chapter_no_index);
        let volume_no = value_optional_string(&row, volume_no_index);
        let number = row
            .get(number_index)
            .and_then(Value::as_f64)
            .context("Kagane book index has an invalid sort number")?;
        let title = chapter_title(&title, chapter_no.as_deref(), volume_no.as_deref());
        let url = origin.join(&format!("/series/{series_id}/reader/{id}"))?;
        chapters.push((number, Chapter { id, title, url }));
    }
    chapters.sort_by(|left, right| right.0.total_cmp(&left.0));
    Ok(chapters.into_iter().map(|(_, chapter)| chapter).collect())
}

fn value_string(row: &[Value], index: usize, field: &str) -> Result<String> {
    row.get(index)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("Kagane book index has an invalid `{field}` value"))
}

fn value_optional_string(row: &[Value], index: usize) -> Option<String> {
    row.get(index)?.as_str().map(str::to_owned)
}

fn chapter_title(title: &str, chapter_no: Option<&str>, volume_no: Option<&str>) -> String {
    let title = title.trim();
    if !title.is_empty() {
        title.to_owned()
    } else if let Some(chapter_no) = chapter_no.filter(|value| !value.trim().is_empty()) {
        format!("Chapter {chapter_no}")
    } else if let Some(volume_no) = volume_no.filter(|value| !value.trim().is_empty()) {
        format!("Volume {volume_no}")
    } else {
        "Chapter".into()
    }
}

fn parse_page_urls(challenge: &ChallengeDto, chapter_id: &str) -> Result<Vec<Url>> {
    let chapter_id = validate_uuid(chapter_id)?;
    ensure!(
        !challenge.access_token.is_empty(),
        "Kagane returned an empty book access token"
    );
    let mut cache_url = Url::parse(&challenge.cache_url).context("parse Kagane cache URL")?;
    let cache_host = cache_url.host_str().unwrap_or_default();
    ensure!(
        cache_url.scheme() == "https"
            && cache_url.username().is_empty()
            && cache_url.password().is_none()
            && ALLOWED_HOSTS
                .iter()
                .any(|host| { cache_host == *host || cache_host.ends_with(&format!(".{host}")) }),
        "Kagane returned an unsafe page cache URL"
    );
    cache_url.set_path("/");
    cache_url.set_query(None);
    cache_url.set_fragment(None);
    let pages = challenge
        .manifest
        .as_ref()
        .map(|manifest| manifest.pages.as_slice())
        .unwrap_or_default();
    ensure!(!pages.is_empty(), "Kagane challenge has no page manifest");

    let mut pages = pages.iter().collect::<Vec<_>>();
    pages.sort_by_key(|page| page.page_no);
    let mut urls = Vec::with_capacity(pages.len());
    let mut seen = HashSet::new();
    for page in pages {
        let page_id = validate_uuid(&page.page_id).context("invalid Kagane page UUID")?;
        let extension = page.ext.as_deref().unwrap_or("jxl");
        ensure!(
            !extension.is_empty()
                && extension.len() <= 8
                && extension.bytes().all(|byte| byte.is_ascii_alphanumeric()),
            "Kagane returned an invalid image extension"
        );
        let mut url = cache_url.join(&format!(
            "/api/v2/books/page/original/{chapter_id}/{page_id}.{extension}"
        ))?;
        url.query_pairs_mut()
            .append_pair("token", &challenge.access_token);
        if seen.insert(url.as_str().to_owned()) {
            urls.push(url);
        }
    }
    ensure!(!urls.is_empty(), "Kagane returned no usable page URLs");
    Ok(urls)
}

#[derive(Deserialize)]
struct SearchDto {
    #[serde(default)]
    content: Vec<SearchEntry>,
    #[serde(default = "default_last")]
    last: bool,
}

fn default_last() -> bool {
    true
}

#[derive(Deserialize)]
struct SearchEntry {
    #[serde(rename = "series_id")]
    id: String,
    title: String,
    #[serde(rename = "cover_image_id")]
    cover_image: Option<String>,
}

#[derive(Deserialize)]
struct BookIndexDto {
    count: usize,
    fields: Vec<String>,
    #[allow(dead_code)]
    groups: Vec<Value>,
    books: Vec<Vec<Value>>,
}

#[derive(Deserialize)]
struct IntegrityDto {
    token: String,
    #[allow(dead_code)]
    exp: i64,
}

#[derive(Deserialize)]
struct ChallengeDto {
    access_token: String,
    cache_url: String,
    manifest: Option<ManifestDto>,
}

#[derive(Deserialize)]
struct ManifestDto {
    #[serde(default)]
    pages: Vec<PageDto>,
}

#[derive(Deserialize)]
struct PageDto {
    page_no: u32,
    page_id: String,
    ext: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_series_and_chapter_uuids_from_kagane_urls() {
        let series =
            Url::parse("https://kagane.moe/series/berserk-801513ba-a712-498c-8f57-cae55b38cc92")
                .unwrap();
        assert_eq!(
            series_id_from_url(&series).as_deref(),
            Some("801513ba-a712-498c-8f57-cae55b38cc92")
        );
        let chapter = Url::parse(
            "https://kagane.moe/series/801513ba-a712-498c-8f57-cae55b38cc92/reader/b00acc54-2bf1-440e-8f33-da87227d82d6",
        )
        .unwrap();
        assert_eq!(
            chapter_id_from_url(&chapter).as_deref(),
            Some("b00acc54-2bf1-440e-8f33-da87227d82d6")
        );
        assert!(
            series_id_from_url(&Url::parse("https://kagane.moe/reader/not-an-id").unwrap())
                .is_none()
        );
    }

    #[test]
    fn rejects_http_lookalike_and_userinfo_urls() {
        for raw in [
            "http://kagane.moe/series/801513ba-a712-498c-8f57-cae55b38cc92",
            "https://kagane.moe.attacker.invalid/series/801513ba-a712-498c-8f57-cae55b38cc92",
            "https://user@kagane.moe/series/801513ba-a712-498c-8f57-cae55b38cc92",
        ] {
            assert!(validate_series_url(raw).is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn parses_search_results_and_cover_urls() {
        let origin = Url::parse(BASE).unwrap();
        let body = br#"{
            "content": [{
                "series_id": "801513ba-a712-498c-8f57-cae55b38cc92",
                "title": "Berserk",
                "cover_image_id": "cafe-image"
            }],
            "last": true,
            "total_elements": 1,
            "total_pages": 1
        }"#;
        let dto: SearchDto = parse_json(body).unwrap();
        let entry = dto.content.into_iter().next().unwrap();
        let series_id = validate_uuid(&entry.id).unwrap();
        assert_eq!(entry.title, "Berserk");
        assert_eq!(
            series_url(&origin, &series_id).unwrap().as_str(),
            format!("{BASE}/series/{series_id}")
        );
        assert_eq!(
            image_endpoint(&origin, "cafe-image").unwrap().as_str(),
            format!("{BASE}/api/v2/image/cafe-image")
        );
        assert!(image_endpoint(&origin, "../reader").is_err());
    }

    #[test]
    fn parses_compact_chapter_index_using_declared_column_order() {
        let origin = Url::parse(BASE).unwrap();
        let series_id = "801513ba-a712-498c-8f57-cae55b38cc92";
        let dto: BookIndexDto = serde_json::from_value(json!({
            "count": 2,
            "fields": ["title", "book_id", "volume_no", "sort_no", "chapter_no"],
            "groups": [],
            "books": [
                ["Newest", "b00acc54-2bf1-440e-8f33-da87227d82d6", null, 20.0, "20"],
                ["", "30196491-8fc2-4961-8886-a58f898b1b3e", "1", 1.0, null]
            ]
        }))
        .unwrap();
        let chapters = parse_book_index(dto, &origin, series_id).unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "Newest");
        assert_eq!(chapters[1].title, "Volume 1");
        assert_eq!(chapters[0].id, "b00acc54-2bf1-440e-8f33-da87227d82d6");
    }

    #[test]
    fn builds_reader_page_urls_with_token_sorted_and_deduplicated() {
        let challenge: ChallengeDto = serde_json::from_value(json!({
            "access_token": "secret-token",
            "cache_url": "https://cdn.kagane.moe/",
            "manifest": { "pages": [
                {"page_no": 2,"page_id":"b00acc54-2bf1-440e-8f33-da87227d82d6","ext":"jpg"},
                {"page_no": 1,"page_id":"30196491-8fc2-4961-8886-a58f898b1b3e"},
                {"page_no": 2,"page_id":"b00acc54-2bf1-440e-8f33-da87227d82d6","ext":"jpg"}
            ]}
        }))
        .unwrap();
        let chapter_id = "801513ba-a712-498c-8f57-cae55b38cc92";
        let pages = parse_page_urls(&challenge, chapter_id).unwrap();
        assert_eq!(pages.len(), 2);
        assert!(pages[0].path().ends_with("/original/801513ba-a712-498c-8f57-cae55b38cc92/30196491-8fc2-4961-8886-a58f898b1b3e.jxl"));
        assert_eq!(
            pages[0]
                .query_pairs()
                .find(|(key, _)| key == "token")
                .unwrap()
                .1,
            "secret-token"
        );
        assert!(pages[1].path().ends_with("/original/801513ba-a712-498c-8f57-cae55b38cc92/b00acc54-2bf1-440e-8f33-da87227d82d6.jpg"));
    }

    #[test]
    fn reports_html_verification_body_instead_of_json_parse_noise() {
        let error =
            parse_json::<Value>(b"<!doctype html><title>Verify you are human</title>").unwrap_err();
        assert!(error.to_string().contains("HTML instead of JSON"));
    }

    #[test]
    fn search_body_matches_kagane_source_index_shape() {
        assert_eq!(
            search_request_body("Berserk"),
            json!({
                "title": "Berserk",
                "source_type": ["Official", "Unofficial", "Mixed"],
                "content_lang": ["en"]
            })
        );
    }

    #[test]
    fn append_search_results_skips_empty_titles() {
        let origin = Url::parse(BASE).unwrap();
        let dto: SearchDto = serde_json::from_value(json!({
            "content": [
                {
                    "series_id": "801513ba-a712-498c-8f57-cae55b38cc92",
                    "title": "   ",
                    "cover_image_id": null
                },
                {
                    "series_id": "30196491-8fc2-4961-8886-a58f898b1b3e",
                    "title": "Berserk",
                    "cover_image_id": null
                }
            ],
            "last": true
        }))
        .unwrap();
        let mut mangas = Vec::new();
        append_search_results(dto, &origin, 10, &mut mangas).unwrap();
        assert_eq!(mangas.len(), 1);
        assert_eq!(mangas[0].title, "Berserk");
    }
}
