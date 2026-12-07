//! MangaDex v5 API client helpers.
//!
//! This module contains API calls and response mapping only. It never loads
//! covers or page images into a browser. Chapter image URLs are returned for
//! native/headless download callers, which remain responsible for writing the
//! files and CBZ metadata.

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::{header, Client, StatusCode, Url};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API_BASE: &str = "https://api.mangadex.org";
const USER_AGENT: &str = "RustyNeko/0.1 (native manga client)";
const API_DELAY: Duration = Duration::from_millis(1_600);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);
const FEED_PAGE_SIZE: usize = 500;
const MAX_SEARCH_RESULTS: usize = 100;

#[derive(Clone, Debug)]
pub struct MangaResult {
    /// MangaDex UUID. Use this as the stable provider ID in bookmarks.
    pub id: String,
    pub title: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Chapter {
    /// MangaDex chapter UUID.
    pub id: String,
    /// API chapter number, if provided by the uploader.
    pub chapter_number: Option<String>,
    /// Uploader-provided chapter title, if present.
    pub title: Option<String>,
    /// Scanlation group UUID, retained to support attribution and withdrawal handling.
    pub scanlation_group_id: Option<String>,
    /// Scanlation group display name, retained for chapter titles/ComicInfo metadata.
    pub scanlation_group_name: Option<String>,
    pub volume: Option<String>,
    pub translated_language: String,
    pub published_at: Option<String>,
    pub readable_at: Option<String>,
}

impl Chapter {
    /// Human-readable label that preserves the scanlation credit.
    pub fn display_title(&self) -> String {
        let number = self
            .chapter_number
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|value| format!("Chapter {value}"));
        let title = self
            .title
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(str::trim);
        let mut label = match (number, title) {
            (Some(number), Some(title)) => format!("{number} · {title}"),
            (Some(number), None) => number,
            (None, Some(title)) => title.to_owned(),
            (None, None) => "Oneshot".to_owned(),
        };
        if let Some(group) = self
            .scanlation_group_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        {
            label.push_str(" · ");
            label.push_str(group.trim());
        }
        label
    }
}

/// Search MangaDex by title. The query is paged by MangaDex's normal 100-item
/// maximum; no cover URL is returned because web clients must not hotlink it.
pub async fn search(client: &Client, query: &str, limit: usize) -> Result<Vec<MangaResult>> {
    let query = query.trim();
    ensure!(!query.is_empty(), "MangaDex search query is empty");
    ensure!(query.len() <= 200, "MangaDex search query is too long");
    if limit == 0 {
        return Ok(Vec::new());
    }

    let request_limit = limit.min(MAX_SEARCH_RESULTS);
    let url = Url::parse_with_params(
        &format!("{API_BASE}/manga"),
        &[
            ("title", query),
            ("limit", &request_limit.to_string()),
            ("offset", "0"),
            ("order[relevance]", "desc"),
            ("contentRating[]", "safe"),
            ("contentRating[]", "suggestive"),
            ("contentRating[]", "erotica"),
        ],
    )?;
    let payload = request_json(client, url, API_DELAY).await?;
    parse_manga_results(&payload, request_limit)
}

#[cfg(feature = "gui")]
pub async fn popular(
    client: &Client,
    limit: usize,
    request_delay: Duration,
) -> Result<Vec<MangaResult>> {
    let limit = limit.min(MAX_SEARCH_RESULTS);
    if limit == 0 {
        return Ok(Vec::new());
    }
    let request_limit = limit.to_string();
    let url = Url::parse_with_params(
        &format!("{API_BASE}/manga"),
        &[
            ("limit", request_limit.as_str()),
            ("order[followedCount]", "desc"),
            ("availableTranslatedLanguage[]", "en"),
            ("contentRating[]", "safe"),
            ("contentRating[]", "suggestive"),
        ],
    )?;
    let payload = request_json(client, url, request_delay.max(API_DELAY)).await?;
    parse_manga_results(&payload, limit)
}

fn parse_manga_results(payload: &Value, limit: usize) -> Result<Vec<MangaResult>> {
    let entries = payload
        .get("data")
        .and_then(Value::as_array)
        .context("MangaDex manga response has no data array")?;

    let mut results = Vec::new();
    for entry in entries.iter().take(limit) {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_uuid(id) {
            continue;
        }
        let title = localized_text(
            entry
                .get("attributes")
                .and_then(|attributes| attributes.get("title")),
        );
        if title.is_empty() {
            continue;
        }
        results.push(MangaResult {
            id: id.to_owned(),
            title,
        });
    }
    Ok(results)
}

/// Load all available translated chapters for one MangaDex manga.
///
/// Pagination uses the official 500-row feed maximum and pauses at least 1.6s
/// before each API request. `translated_language` should be an ISO language
/// code such as `en`; passing `None` includes every language.
pub async fn list_chapters(
    client: &Client,
    manga_id: &str,
    translated_language: Option<&str>,
) -> Result<Vec<Chapter>> {
    ensure!(is_uuid(manga_id), "invalid MangaDex manga UUID");
    if let Some(language) = translated_language {
        ensure!(
            !language.is_empty()
                && language.len() <= 5
                && language
                    .chars()
                    .all(|character| character.is_ascii_alphabetic() || character == '-'),
            "invalid translated-language code"
        );
    }

    let mut chapters = Vec::new();
    let mut offset = 0usize;
    loop {
        let mut query = vec![
            ("limit", FEED_PAGE_SIZE.to_string()),
            ("offset", offset.to_string()),
            ("includeFutureUpdates", "0".to_owned()),
            ("includes[]", "scanlation_group".to_owned()),
            ("order[readableAt]", "desc".to_owned()),
        ];
        if let Some(language) = translated_language {
            query.push(("translatedLanguage[]", language.to_owned()));
        }
        query.extend([
            ("contentRating[]", "safe".to_owned()),
            ("contentRating[]", "suggestive".to_owned()),
            ("contentRating[]", "erotica".to_owned()),
        ]);
        let endpoint = format!("{API_BASE}/manga/{manga_id}/feed");
        let url = Url::parse_with_params(&endpoint, &query)?;
        let payload = request_json(client, url, API_DELAY).await?;
        let entries = payload
            .get("data")
            .and_then(Value::as_array)
            .context("MangaDex feed response has no data array")?;
        let page_count = entries.len();
        for entry in entries {
            if let Some(chapter) = parse_chapter(entry, translated_language) {
                chapters.push(chapter);
            }
        }

        let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
        offset = offset.saturating_add(page_count);
        if page_count < FEED_PAGE_SIZE || offset >= total || page_count == 0 {
            break;
        }
    }
    Ok(chapters)
}

/// Resolve one MangaDex chapter through the official @Home endpoint and return
/// the ordered original-quality page URLs. This function does not fetch any
/// page bytes. The returned host is strictly validated as HTTPS and MangaDex
/// controlled.
pub async fn chapter_pages(client: &Client, chapter_id: &str) -> Result<Vec<Url>> {
    ensure!(is_uuid(chapter_id), "invalid MangaDex chapter UUID");
    let endpoint = Url::parse(&format!("{API_BASE}/at-home/server/{chapter_id}"))?;
    let payload = request_json(client, endpoint, API_DELAY).await?;
    let base_url = payload
        .get("baseUrl")
        .and_then(Value::as_str)
        .context("MangaDex @Home response has no baseUrl")?;
    let base_url = Url::parse(base_url).context("parse MangaDex @Home baseUrl")?;
    ensure_at_home_host(&base_url)?;

    let chapter = payload
        .get("chapter")
        .context("MangaDex @Home response has no chapter object")?;
    let hash = chapter
        .get("hash")
        .and_then(Value::as_str)
        .context("MangaDex @Home response has no chapter hash")?;
    ensure!(
        !hash.is_empty()
            && hash.len() <= 128
            && hash
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-'),
        "invalid MangaDex @Home chapter hash"
    );
    let files = chapter
        .get("data")
        .and_then(Value::as_array)
        .context("MangaDex @Home response has no original page list")?;
    ensure!(
        !files.is_empty(),
        "MangaDex chapter has no downloadable pages"
    );

    let mut pages = Vec::with_capacity(files.len());
    for file in files {
        let filename = file
            .as_str()
            .context("invalid filename in MangaDex @Home page list")?;
        ensure!(safe_filename(filename), "unsafe MangaDex page filename");
        let mut page_url = base_url.clone();
        page_url
            .path_segments_mut()
            .map_err(|_| anyhow!("invalid MangaDex @Home baseUrl"))?
            .pop_if_empty()
            .push("data")
            .push(hash)
            .push(filename);
        ensure_at_home_host(&page_url)?;
        pages.push(page_url);
    }
    Ok(pages)
}

async fn request_json(client: &Client, url: Url, delay: Duration) -> Result<Value> {
    let mut attempt = 0u8;
    loop {
        tokio::time::sleep(delay).await;
        let response = client
            .get(url.clone())
            .header(header::USER_AGENT, USER_AGENT)
            .header(header::ACCEPT, "application/json")
            // Deliberately do not add a Via header.
            .send()
            .await
            .with_context(|| format!("request MangaDex endpoint {}", url.path()))?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS && attempt == 0 {
            let retry_after = retry_after_delay(response.headers()).max(delay);
            tokio::time::sleep(retry_after).await;
            attempt += 1;
            continue;
        }
        let response = response
            .error_for_status()
            .with_context(|| format!("MangaDex endpoint {} returned an error", url.path()))?;
        return response
            .json::<Value>()
            .await
            .context("decode MangaDex JSON response");
    }
}

fn parse_chapter(entry: &Value, requested_language: Option<&str>) -> Option<Chapter> {
    if entry.get("type").and_then(Value::as_str) != Some("chapter") {
        return None;
    }
    let id = entry.get("id")?.as_str()?;
    if !is_uuid(id) {
        return None;
    }
    let attributes = entry.get("attributes")?;
    let translated_language = attributes
        .get("translatedLanguage")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if requested_language
        .is_some_and(|language| !translated_language.eq_ignore_ascii_case(language))
    {
        return None;
    }

    let mut scanlation_group_id = None;
    let mut scanlation_group_name = None;
    if let Some(relationships) = entry.get("relationships").and_then(Value::as_array) {
        for relationship in relationships {
            if relationship.get("type").and_then(Value::as_str) != Some("scanlation_group") {
                continue;
            }
            let group_id = relationship.get("id").and_then(Value::as_str);
            if group_id.is_some_and(is_uuid) {
                scanlation_group_id = group_id.map(str::to_owned);
            }
            scanlation_group_name = relationship
                .get("attributes")
                .and_then(|attributes| attributes.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            break;
        }
    }

    Some(Chapter {
        id: id.to_owned(),
        chapter_number: attributes
            .get("chapter")
            .and_then(Value::as_str)
            .map(str::to_owned),
        title: attributes
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
        scanlation_group_id,
        scanlation_group_name,
        volume: attributes
            .get("volume")
            .and_then(Value::as_str)
            .map(str::to_owned),
        translated_language,
        published_at: attributes
            .get("publishAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
        readable_at: attributes
            .get("readableAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn localized_text(value: Option<&Value>) -> String {
    let Some(value) = value.and_then(Value::as_object) else {
        return String::new();
    };
    for language in ["en", "ja-ro", "ja"] {
        if let Some(text) = value.get(language).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return text.trim().to_owned();
            }
        }
    }
    value
        .values()
        .find_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23].iter().all(|index| bytes[*index] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit())
}

fn ensure_at_home_host(url: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "https",
        "MangaDex @Home host must use HTTPS"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "invalid @Home URL credentials"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "invalid @Home URL suffix"
    );
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    ensure!(
        host == "uploads.mangadex.org"
            || host == "mangadex.network"
            || host.ends_with(".mangadex.network"),
        "MangaDex @Home returned a non-MangaDex host"
    );
    Ok(())
}

fn safe_filename(filename: &str) -> bool {
    !filename.is_empty()
        && filename.len() <= 255
        && !filename.starts_with('.')
        && !filename.contains("..")
        && filename.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
}

pub(crate) fn retry_after_delay(headers: &header::HeaderMap) -> Duration {
    let Some(value) = headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
    else {
        return Duration::from_secs(60);
    };
    let delay = if let Ok(seconds) = value.trim().parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        retry_after_http_date(value.trim()).unwrap_or(Duration::from_secs(60))
    };
    delay.min(MAX_RETRY_AFTER)
}

fn retry_after_http_date(value: &str) -> Option<Duration> {
    // RFC 7231 IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`.
    let mut parts = value.split_ascii_whitespace();
    let _weekday = parts.next()?;
    let day = parts.next()?.parse::<u32>().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts.next()?.parse::<i64>().ok()?;
    let time = parts.next()?;
    if parts.next()? != "GMT" {
        return None;
    }
    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second = time_parts.next()?.parse::<i64>().ok()?;
    if hour > 23 || minute > 59 || second > 60 || !(1..=31).contains(&day) {
        return None;
    }
    let target = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(Duration::from_secs(target.saturating_sub(now).max(0) as u64))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = month as i64;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn caps_retry_after_delay_for_large_seconds_and_future_http_dates() {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::RETRY_AFTER, "999999".parse().unwrap());
        assert_eq!(retry_after_delay(&headers), MAX_RETRY_AFTER);

        headers.insert(
            header::RETRY_AFTER,
            "Wed, 01 Jan 2098 00:00:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after_delay(&headers), MAX_RETRY_AFTER);

        headers.insert(header::RETRY_AFTER, "15".parse().unwrap());
        assert_eq!(retry_after_delay(&headers), Duration::from_secs(15));
    }

    #[test]
    fn parse_chapter_filters_translated_language_case_insensitively() {
        let entry = json!({
            "id": "801513ba-a712-498c-8f57-cae55b38cc92",
            "type": "chapter",
            "attributes": {
                "chapter": "1",
                "title": "Start",
                "translatedLanguage": "EN",
                "publishAt": "2026-12-05T12:00:00+00:00",
                "readableAt": "2026-12-06T12:00:00+00:00"
            },
            "relationships": []
        });
        let chapter = parse_chapter(&entry, Some("en")).expect("EN should match en");
        assert_eq!(chapter.translated_language, "EN");
        assert_eq!(
            chapter.published_at.as_deref(),
            Some("2026-12-05T12:00:00+00:00")
        );
        assert!(parse_chapter(&entry, Some("ja")).is_none());
    }
}
