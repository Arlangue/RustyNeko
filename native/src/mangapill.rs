//! MangaPill HTML connector.
//!
//! The selectors and URL shapes follow HaruNeko's MangaPill scraper and its
//! Chainsaw Man E2E fixture. This module returns typed results and page URLs;
//! callers remain responsible for request pacing and downloading page bytes.

use anyhow::{bail, ensure, Context, Result};
use reqwest::{header, Client, Url};
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::sync::OnceLock;

fn cached_selector(slot: &'static OnceLock<Selector>, pattern: &str) -> &'static Selector {
    slot.get_or_init(|| Selector::parse(pattern).expect("static CSS selector"))
}

const BASE: &str = "https://mangapill.com";
const SITE_HOST: &str = "mangapill.com";

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Manga {
    /// MangaPill path, for example `/manga/723/chainsaw-man`.
    pub id: String,
    pub title: String,
    pub url: Url,
    pub cover_url: Option<Url>,
}

#[derive(Clone, Debug)]
pub struct Chapter {
    /// Chapter path, for example `/chapters/723-10122000/chainsaw-man-chapter-122`.
    pub id: String,
    pub title: String,
    pub url: Url,
}

/// Search MangaPill's HTML search results. The site exposes query search at
/// `/search?q=<query>&page=1`; `limit` is applied to that first result page.
/// Request pacing is deliberately left to the caller.
pub async fn search(client: &Client, query: &str, limit: usize) -> Result<Vec<Manga>> {
    let query = query.trim();
    ensure!(!query.is_empty(), "MangaPill search query is empty");
    ensure!(query.len() <= 200, "MangaPill search query is too long");
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut url = Url::parse(BASE)?.join("/search")?;
    url.query_pairs_mut()
        .append_pair("q", query)
        .append_pair("page", "1");
    let (body, response_url) = fetch_html(client, url, &Url::parse(BASE)?.join("/search")?).await?;
    parse_search_results(&body, &response_url, limit)
}

/// Load a manga page and parse its chapter links from `div#chapters div a`,
/// matching HaruNeko's `ChaptersSinglePageCSS` rule.
pub async fn list_chapters(client: &Client, manga_url: &str) -> Result<Vec<Chapter>> {
    let manga_url = validate_manga_url(manga_url)?;
    let (body, response_url) = fetch_html(client, manga_url.clone(), &manga_url).await?;
    parse_chapters(&body, &response_url)
}

/// Load a chapter HTML page and return the lazy-loaded reader image URLs.
/// No image bytes are fetched by this function.
pub async fn page_urls(client: &Client, chapter_url: &str) -> Result<Vec<Url>> {
    let chapter_url = validate_chapter_url(chapter_url)?;
    let (body, response_url) = fetch_html(client, chapter_url.clone(), &chapter_url).await?;
    parse_page_urls(&body, &response_url)
}

fn validate_manga_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("parse MangaPill manga URL")?;
    ensure!(
        url.scheme() == "https" && url.host_str() == Some(SITE_HOST),
        "expected an HTTPS mangapill.com manga URL"
    );
    let segments = url
        .path_segments()
        .context("MangaPill manga URL has no path")?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    ensure!(
        segments.len() >= 2
            && segments[0] == "manga"
            && !segments[1].is_empty()
            && segments[1].bytes().all(|byte| byte.is_ascii_digit()),
        "expected a MangaPill /manga/<numeric-id>/<slug> URL"
    );
    Ok(url)
}

fn validate_chapter_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("parse MangaPill chapter URL")?;
    ensure!(
        url.scheme() == "https" && url.host_str() == Some(SITE_HOST),
        "expected an HTTPS mangapill.com chapter URL"
    );
    let segments = url
        .path_segments()
        .context("MangaPill chapter URL has no path")?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    ensure!(
        segments.len() >= 2
            && segments[0] == "chapters"
            && !segments[1].is_empty()
            && segments[1].bytes().any(|byte| byte.is_ascii_digit())
            && segments[1]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-'),
        "expected a MangaPill /chapters/<id>/<slug> URL"
    );
    Ok(url)
}

async fn fetch_html(client: &Client, url: Url, referer: &Url) -> Result<(String, Url)> {
    ensure!(
        url.scheme() == "https" && url.host_str() == Some(SITE_HOST),
        "refusing to request a non-MangaPill URL"
    );
    let response = client
        .get(url)
        .header(header::REFERER, referer.as_str())
        .send()
        .await
        .context("request MangaPill page")?;
    let final_url = response.url().clone();
    ensure!(
        final_url.scheme() == "https" && final_url.host_str() == Some(SITE_HOST),
        "MangaPill redirected outside its HTTPS site"
    );
    let status = response.status();
    let body = response.text().await.context("read MangaPill HTML")?;
    validate_response(&body)?;
    ensure!(status.is_success(), "MangaPill returned HTTP {status}");
    Ok((body, final_url))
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
        bail!("MangaPill returned an anti-bot challenge; request stopped");
    }
    Ok(())
}

fn parse_search_results(body: &str, page_url: &Url, limit: usize) -> Result<Vec<Manga>> {
    validate_response(body)?;
    let document = Html::parse_document(body);
    static ANCHORS: OnceLock<Selector> = OnceLock::new();
    static TITLE_NODES: OnceLock<Selector> = OnceLock::new();
    static IMAGES: OnceLock<Selector> = OnceLock::new();
    let anchors = cached_selector(&ANCHORS, "div.container div.grid a[href*='/manga/']");
    let title_nodes = cached_selector(&TITLE_NODES, ".font-black");
    let images = cached_selector(&IMAGES, "figure img");

    // MangaPill currently emits separate cover and title anchors for each
    // result card. Merge both by manga path and prefer the visible title text.
    let mut by_path = HashMap::<String, usize>::new();
    let mut title_quality = Vec::<u8>::new();
    let mut mangas = Vec::<Manga>::new();
    for anchor in document.select(anchors) {
        let Some(href) = anchor.value().attr("href") else {
            continue;
        };
        let Ok(url) = page_url.join(href) else {
            continue;
        };
        let Ok(url) = validate_manga_url(url.as_str()) else {
            continue;
        };
        let key = url.path().to_owned();

        let visible_title = anchor
            .select(title_nodes)
            .next()
            .map(element_text)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let text = element_text(anchor);
                (!text.is_empty()).then_some(text)
            });
        let (title, quality) = if let Some(title) = visible_title {
            (title, 3)
        } else if let Some(title) = anchor
            .value()
            .attr("title")
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            (title.to_owned(), 2)
        } else if let Some(title) = anchor
            .select(images)
            .next()
            .and_then(|image| image.value().attr("alt"))
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            (title.to_owned(), 1)
        } else {
            continue;
        };
        let cover_url = anchor
            .select(images)
            .next()
            .and_then(|image| {
                image
                    .value()
                    .attr("data-src")
                    .or_else(|| image.value().attr("src"))
            })
            .and_then(|src| page_url.join(src).ok())
            .filter(|url| url.scheme() == "https");

        if let Some(index) = by_path.get(&key).copied() {
            if quality > title_quality[index] {
                mangas[index].title = title;
                title_quality[index] = quality;
            }
            if mangas[index].cover_url.is_none() {
                mangas[index].cover_url = cover_url;
            }
            continue;
        }

        by_path.insert(key.clone(), mangas.len());
        title_quality.push(quality);
        mangas.push(Manga {
            id: key,
            title,
            url,
            cover_url,
        });
    }
    mangas.truncate(limit);
    Ok(mangas)
}

fn parse_chapters(body: &str, page_url: &Url) -> Result<Vec<Chapter>> {
    validate_response(body)?;
    let document = Html::parse_document(body);
    static ANCHORS: OnceLock<Selector> = OnceLock::new();
    let anchors = cached_selector(&ANCHORS, "div#chapters div a[href*='/chapters/']");
    let mut seen = std::collections::HashSet::new();
    let mut chapters = Vec::new();
    for anchor in document.select(anchors) {
        let Some(href) = anchor.value().attr("href") else {
            continue;
        };
        let Ok(url) = page_url.join(href) else {
            continue;
        };
        let Ok(url) = validate_chapter_url(url.as_str()) else {
            continue;
        };
        let id = url
            .path_segments()
            .and_then(|segments| segments.filter(|segment| !segment.is_empty()).nth(1))
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            continue;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        let title = {
            let text = element_text(anchor);
            if text.is_empty() {
                anchor
                    .value()
                    .attr("title")
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                text
            }
        };
        if !title.is_empty() {
            chapters.push(Chapter { id, title, url });
        }
    }
    ensure!(
        !chapters.is_empty(),
        "no chapters found with div#chapters div a; MangaPill may have changed its markup"
    );
    Ok(chapters)
}

fn parse_page_urls(body: &str, page_url: &Url) -> Result<Vec<Url>> {
    validate_response(body)?;
    let document = Html::parse_document(body);
    static IMAGES: OnceLock<Selector> = OnceLock::new();
    let images = cached_selector(&IMAGES, "img.js-page, img[alt*='Page']");
    let mut seen = std::collections::HashSet::new();
    let mut urls = Vec::new();
    for image in document.select(images) {
        let Some(src) = image
            .value()
            .attr("data-src")
            .or_else(|| image.value().attr("src"))
        else {
            continue;
        };
        if src.starts_with("data:") {
            continue;
        }
        let Ok(url) = page_url.join(src) else {
            continue;
        };
        if url.scheme() == "https"
            && url.host_str() != Some(SITE_HOST)
            && seen.insert(url.as_str().to_owned())
        {
            urls.push(url);
        }
    }
    ensure!(
        !urls.is_empty(),
        "no page images found with img.js-page or img[alt*='Page']; MangaPill may have changed its markup"
    );
    Ok(urls)
}

fn element_text(element: scraper::ElementRef<'_>) -> String {
    element
        .text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_chapter_url_requires_digits_and_hyphens_only() {
        assert!(validate_chapter_url(
            "https://mangapill.com/chapters/2-10001000/berserk-chapter-1"
        )
        .is_ok());
        assert!(validate_chapter_url("https://mangapill.com/chapters/123-abc/slug").is_err());
        assert!(validate_chapter_url("https://mangapill.com/chapters/abc/slug").is_err());
    }

    #[test]
    fn validate_response_allows_captcha_in_title_and_blocks_challenges() {
        let normal = "<html><title>Captcha Hunter - MangaPill</title><body>Chapter 1</body></html>";
        assert!(validate_response(normal).is_ok());

        let challenge =
            "<html><title>Just a moment...</title><div class=\"cf-turnstile\"></div></html>";
        let err = validate_response(challenge).unwrap_err();
        assert!(err.to_string().contains("anti-bot challenge"));
    }
}
