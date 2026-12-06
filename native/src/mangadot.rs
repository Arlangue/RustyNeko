//! MangaDot's JSON API connector.
//!
//! Endpoint and field names follow the current Keiyoushi MangaDot extension.
//! This module only returns manga, chapter and image URLs; callers pace
//! requests and download bytes.

use anyhow::{bail, ensure, Context, Result};
use reqwest::{header, Client, Url};
use serde_json::Value;
use std::collections::HashSet;

const BASE: &str = "https://mangadot.net";
const SITE_HOSTS: &[&str] = &["mangadot.net", "mangadot.to"];
const SEARCH_LIMIT: usize = 56;
const DEFAULT_LANGUAGE: &str = "en";

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Manga {
    /// MangaDot's numeric manga ID.
    pub id: String,
    pub title: String,
    pub url: Url,
    pub cover_url: Option<Url>,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Chapter {
    /// MangaDot chapter ID.
    pub id: String,
    /// Upload source used by MangaDot to choose its image API endpoint.
    pub source: String,
    pub title: String,
    pub url: Url,
    pub scanlation_group_id: Option<String>,
    pub scanlation_group_name: Option<String>,
    pub added_at: Option<String>,
}

/// Search MangaDot's `/api/search` endpoint. The web extension uses the
/// `search`, `lang`, `page`, `limit`, and `adult` query parameters.
pub async fn search(client: &Client, query: &str, limit: usize) -> Result<Vec<Manga>> {
    let query = query.trim();
    ensure!(!query.is_empty(), "MangaDot search query is empty");
    ensure!(query.len() <= 200, "MangaDot search query is too long");
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut url = Url::parse(BASE)?.join("/api/search")?;
    url.query_pairs_mut()
        .append_pair("lang", DEFAULT_LANGUAGE)
        .append_pair("search", query)
        .append_pair("page", "1")
        .append_pair("limit", &limit.min(SEARCH_LIMIT).to_string())
        // The extension defaults to adult content hidden. Keep the desktop
        // connector in that safe default until it exposes its own preference.
        .append_pair("adult", "0");
    let (body, response_url) = fetch_json(client, url, &Url::parse(BASE)?).await?;
    parse_search_results(&body, &response_url, limit)
}

/// Fetch all English chapter entries from `/api/manga/{id}/chapters/list`.
pub async fn list_chapters(client: &Client, manga_url: &str) -> Result<Vec<Chapter>> {
    let manga_url = validate_manga_url(manga_url)?;
    let manga_id = manga_id(&manga_url).context("MangaDot manga URL has no numeric ID")?;
    let mut url = origin_for(&manga_url)?.join(&format!("/api/manga/{manga_id}/chapters/list"))?;
    url.query_pairs_mut().append_pair("lang", DEFAULT_LANGUAGE);
    let (body, response_url) = fetch_json(client, url, &manga_url).await?;
    parse_chapters(&body, &response_url)
}

/// Load image URLs from `/api/uploads/{id}/images` for user uploads and
/// `/api/chapters/{id}/images` for other chapter sources.
pub async fn page_urls(client: &Client, chapter_url: &str) -> Result<Vec<Url>> {
    let (chapter_url, id, source) = validate_chapter_url(chapter_url)?;
    let segment = if source == "user" {
        "uploads"
    } else {
        "chapters"
    };
    let api_url = origin_for(&chapter_url)?.join(&format!("/api/{segment}/{id}/images"))?;
    let (body, response_url) = fetch_json(client, api_url, &chapter_url).await?;
    parse_page_urls(&body, &response_url)
}

fn is_site_host(host: Option<&str>) -> bool {
    host.is_some_and(|host| SITE_HOSTS.contains(&host))
}

fn origin_for(url: &Url) -> Result<Url> {
    let host = url
        .host_str()
        .filter(|host| is_site_host(Some(*host)))
        .context("expected an HTTPS mangadot.net or mangadot.to URL")?;
    ensure!(url.scheme() == "https", "expected an HTTPS MangaDot URL");
    Url::parse(&format!("https://{host}/")).context("build MangaDot origin")
}

fn validate_manga_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("parse MangaDot manga URL")?;
    ensure!(
        url.scheme() == "https" && is_site_host(url.host_str()),
        "expected an HTTPS mangadot.net manga URL"
    );
    ensure!(
        manga_id(&url).is_some(),
        "expected a MangaDot /manga/<numeric-id> URL"
    );
    Ok(url)
}

fn manga_id(url: &Url) -> Option<String> {
    if !url.path().starts_with("/manga/") {
        return None;
    }
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    if segments.next()? != "manga" {
        return None;
    }
    let id = segments.next()?;
    (id.bytes().all(|byte| byte.is_ascii_digit()) && !id.is_empty()).then(|| id.to_owned())
}

fn validate_chapter_url(raw: &str) -> Result<(Url, String, String)> {
    let url = Url::parse(raw).context("parse MangaDot chapter URL")?;
    ensure!(
        url.scheme() == "https" && is_site_host(url.host_str()),
        "expected an HTTPS mangadot.net chapter URL"
    );
    let segments = url
        .path_segments()
        .context("MangaDot URL has no path")?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let kind = segments.first().copied().unwrap_or_default();
    ensure!(
        kind == "chapter" || kind == "volume",
        "expected a MangaDot /chapter/<id> URL"
    );
    let id = segments.get(1).copied().unwrap_or_default().to_owned();
    ensure!(
        !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
        "expected a numeric MangaDot chapter ID"
    );
    let source = url
        .query_pairs()
        .find(|(key, _)| key == "source")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| "user".to_owned());
    ensure!(
        !source.is_empty()
            && source.len() <= 40
            && source
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid MangaDot source query parameter"
    );
    Ok((url, id, source))
}

async fn fetch_json(client: &Client, url: Url, referer: &Url) -> Result<(Value, Url)> {
    ensure!(
        url.scheme() == "https" && is_site_host(url.host_str()),
        "refusing to request a non-MangaDot URL"
    );
    let response = client
        .get(url)
        .header(header::REFERER, referer.as_str())
        .header(header::ACCEPT, "application/json, text/plain, */*")
        .send()
        .await
        .context("request MangaDot API")?;
    let final_url = response.url().clone();
    ensure!(
        final_url.scheme() == "https" && is_site_host(final_url.host_str()),
        "MangaDot redirected outside its HTTPS site"
    );
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read MangaDot API response")?;
    validate_response(&body)?;
    ensure!(status.is_success(), "MangaDot returned HTTP {status}");
    let json = serde_json::from_str(&body).context("parse MangaDot JSON response")?;
    Ok((json, final_url))
}

fn validate_response(body: &str) -> Result<()> {
    let lower = body.to_ascii_lowercase();
    if lower.contains("cf-chl-")
        || lower.contains("__cf_chl_")
        || (lower.contains("/challenge-platform/") && lower.contains("/orchestrate/"))
        || lower.contains("verify you are human")
        || lower.contains("<title>just a moment")
        || lower.contains("checking your browser")
        || lower.contains("g-recaptcha")
        || lower.contains("h-captcha")
        || lower.contains("hcaptcha.com")
        || lower.contains("cf-turnstile")
        || lower.contains("challenges.cloudflare.com/turnstile")
    {
        bail!("MangaDot returned an anti-bot challenge; request stopped");
    }
    Ok(())
}

fn parse_search_results(body: &Value, page_url: &Url, limit: usize) -> Result<Vec<Manga>> {
    let entries = body
        .get("manga_list")
        .or_else(|| body.get("results"))
        .and_then(Value::as_array)
        .context("MangaDot search response has no manga_list")?;
    let mut seen = HashSet::new();
    let mut mangas = Vec::new();
    for entry in entries {
        let Some(id) = value_string(entry.get("id")) else {
            continue;
        };
        if id.is_empty()
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || !seen.insert(id.clone())
        {
            continue;
        }
        let Some(title) = entry
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
        else {
            continue;
        };
        let mut url = page_url.join(&format!("/manga/{id}"))?;
        url.set_query(None);
        let cover_url = entry
            .get("photo")
            .and_then(Value::as_str)
            .and_then(|photo| page_url.join(photo).ok())
            .filter(|photo| photo.scheme() == "https");
        mangas.push(Manga {
            id,
            title: title.to_owned(),
            url,
            cover_url,
        });
        if mangas.len() >= limit.min(SEARCH_LIMIT) {
            break;
        }
    }
    Ok(mangas)
}

fn parse_chapters(body: &Value, page_url: &Url) -> Result<Vec<Chapter>> {
    let records = body
        .as_array()
        .or_else(|| body.get("chapters").and_then(Value::as_array))
        .context("MangaDot chapter list is not a JSON array")?;
    let mut seen = HashSet::new();
    let mut chapters = Vec::new();
    for record in records {
        let Some(id) = value_string(record.get("id")) else {
            continue;
        };
        let source = record
            .get("source")
            .and_then(Value::as_str)
            .filter(|source| !source.is_empty())
            .unwrap_or("user")
            .to_owned();
        if id.is_empty()
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || !seen.insert((source.clone(), id.clone()))
        {
            continue;
        }
        let language = record.get("language").and_then(Value::as_str);
        if language.is_some_and(|language| !language.eq_ignore_ascii_case(DEFAULT_LANGUAGE)) {
            continue;
        }
        let number = record.get("chapter_number").and_then(number_string);
        let chapter_name = record
            .get("chapter_title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let title = match (number.as_deref(), chapter_name.is_empty()) {
            (Some(number), false) if !chapter_name.contains(number) => {
                format!("Chapter {number}: {chapter_name}")
            }
            (Some(_), false) => chapter_name.to_owned(),
            (Some(number), true) => format!("Chapter {number}"),
            (None, false) => chapter_name.to_owned(),
            (None, true) => "Oneshot".to_owned(),
        };
        let mut url = page_url.join(&format!("/chapter/{id}"))?;
        if source != "user" {
            url.query_pairs_mut().append_pair("source", &source);
        }
        let scanlation_group_id = value_string(record.get("group_id"));
        let scanlation_group_name = record
            .get("groups")
            .and_then(Value::as_array)
            .and_then(|groups| {
                let names = groups
                    .iter()
                    .filter_map(|group| group.get("name").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>();
                (!names.is_empty()).then(|| names.join(" • "))
            })
            .or_else(|| {
                record
                    .get("group_name")
                    .or_else(|| record.get("scanlator_name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
            });
        chapters.push(Chapter {
            id,
            source,
            title,
            url,
            scanlation_group_id,
            scanlation_group_name,
            added_at: record
                .get("date_added")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    ensure!(
        !chapters.is_empty(),
        "MangaDot returned no English chapters"
    );
    Ok(chapters)
}

fn parse_page_urls(body: &Value, page_url: &Url) -> Result<Vec<Url>> {
    let images = body
        .get("images")
        .and_then(Value::as_array)
        .context("MangaDot image response has no images array")?;
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for image in images {
        let Some(raw_url) = image.get("url").and_then(Value::as_str) else {
            continue;
        };
        let Ok(url) = page_url.join(raw_url) else {
            continue;
        };
        if url.scheme() == "https" && seen.insert(url.as_str().to_owned()) {
            urls.push(url);
        }
    }
    ensure!(!urls.is_empty(), "MangaDot returned no usable image URLs");
    Ok(urls)
}

fn value_string(value: Option<&Value>) -> Option<String> {
    value.and_then(|value| match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    })
}

fn number_string(value: &Value) -> Option<String> {
    let number = match value {
        Value::Number(number) => number.to_string(),
        Value::String(string) => string.trim().to_owned(),
        _ => return None,
    };
    if number.is_empty() {
        return None;
    }
    Some(number.strip_suffix(".0").unwrap_or(&number).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_only_mangadot_manga_and_chapter_urls() {
        assert!(validate_manga_url("https://mangadot.net/manga/123/berserk").is_ok());
        assert!(validate_manga_url("https://mangadot.to/manga/123").is_ok());
        assert!(validate_manga_url("https://attacker.example/manga/123").is_err());
        assert!(validate_manga_url("http://mangadot.net/manga/123").is_err());
        assert!(validate_manga_url("https://mangadot.net/manga/not-numeric").is_err());
        assert!(validate_chapter_url("https://mangadot.net/chapter/123?source=user").is_ok());
        assert!(validate_chapter_url("https://mangadot.net/chapter/123?source=official").is_ok());
        assert!(validate_chapter_url("https://attacker.example/chapter/123").is_err());
        assert!(validate_chapter_url("https://mangadot.net/chapter/nope").is_err());
    }

    #[test]
    fn parses_search_results_and_cover_paths() {
        let page_url = Url::parse("https://mangadot.net/api/search").unwrap();
        let body = serde_json::json!({
            "manga_list": [
                {"id": 115, "title": "Berserk", "photo": "/uploads/cover.webp"},
                {"id": "115", "title": "Duplicate", "photo": "/uploads/other.webp"},
                {"id": 22, "title": "Galaxias", "photo": null}
            ]
        });
        let mangas = parse_search_results(&body, &page_url, 20).unwrap();
        assert_eq!(mangas.len(), 2);
        assert_eq!(mangas[0].title, "Berserk");
        assert_eq!(mangas[0].url.as_str(), "https://mangadot.net/manga/115");
        assert_eq!(
            mangas[0].cover_url.as_ref().unwrap().as_str(),
            "https://mangadot.net/uploads/cover.webp"
        );
        assert!(mangas[1].cover_url.is_none());
    }

    #[test]
    fn parses_chapter_titles_source_and_scanlator() {
        let page_url = Url::parse("https://mangadot.net/api/manga/115/chapters/list").unwrap();
        let body = serde_json::json!([
            {
                "id": 31798,
                "chapter_number": 1,
                "chapter_title": "The Brand",
                "language": "en",
                "source": "user",
                "group_id": 17423,
                "groups": [{"name": "Official"}],
                "date_added": "2026-03-17 02:12:20+00"
            },
            {
                "id": 31797,
                "chapter_number": 2.5,
                "chapter_title": "",
                "language": "en",
                "source": "official",
                "scanlator_name": "Publisher"
            },
            {"id": 1, "chapter_number": 1, "language": "ja", "source": "user"}
        ]);
        let chapters = parse_chapters(&body, &page_url).unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "Chapter 1: The Brand");
        assert_eq!(
            chapters[0].added_at.as_deref(),
            Some("2026-03-17 02:12:20+00")
        );
        assert_eq!(
            chapters[0].url.as_str(),
            "https://mangadot.net/chapter/31798"
        );
        assert_eq!(chapters[0].scanlation_group_id.as_deref(), Some("17423"));
        assert_eq!(
            chapters[0].scanlation_group_name.as_deref(),
            Some("Official")
        );
        assert_eq!(chapters[1].title, "Chapter 2.5");
        assert_eq!(
            chapters[1].url.as_str(),
            "https://mangadot.net/chapter/31797?source=official"
        );
    }

    #[test]
    fn parses_unique_https_image_urls() {
        let page_url = Url::parse("https://mangadot.net/api/uploads/31798/images").unwrap();
        let body = serde_json::json!({
            "images": [
                {"url": "/chapters/001.webp"},
                {"url": "https://cdn.example/002.webp"},
                {"url": "https://cdn.example/002.webp"},
                {"url": "http://insecure.example/003.jpg"}
            ]
        });
        let pages = parse_page_urls(&body, &page_url).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].as_str(), "https://mangadot.net/chapters/001.webp");
        assert_eq!(pages[1].as_str(), "https://cdn.example/002.webp");
    }

    #[test]
    fn origin_for_preserves_mangadot_to_host() {
        let to_url = Url::parse("https://mangadot.to/manga/115").unwrap();
        assert_eq!(
            origin_for(&to_url).unwrap().as_str(),
            "https://mangadot.to/"
        );
        let net_url = Url::parse("https://mangadot.net/chapter/1").unwrap();
        assert_eq!(
            origin_for(&net_url).unwrap().as_str(),
            "https://mangadot.net/"
        );
    }

    #[test]
    fn preserves_chapter_zero_instead_of_turning_into_oneshot() {
        let page_url = Url::parse("https://mangadot.to/api/manga/115/chapters/list").unwrap();
        let body = serde_json::json!([
            {"id": 100, "chapter_number": "0", "chapter_title": "", "language": "en", "source": "user"},
            {"id": 101, "chapter_number": 0.0, "chapter_title": "Prologue", "language": "en", "source": "user"},
            {"id": 102, "chapter_number": null, "chapter_title": "", "language": "en", "source": "user"}
        ]);
        let chapters = parse_chapters(&body, &page_url).unwrap();
        assert_eq!(chapters[0].title, "Chapter 0");
        assert_eq!(chapters[1].title, "Chapter 0: Prologue");
        assert_eq!(chapters[2].title, "Oneshot");
        assert_eq!(chapters[0].url.as_str(), "https://mangadot.to/chapter/100");
    }

    #[test]
    fn validate_response_allows_captcha_title_and_blocks_challenges() {
        let json_body = r#"{"manga_list":[{"id":1,"title":"Captcha Hunter"}]}"#;
        assert!(validate_response(json_body).is_ok());

        let challenge =
            "<html><title>Just a moment...</title><div class=\"g-recaptcha\"></div></html>";
        assert!(validate_response(challenge).is_err());
    }
}
