//! Shared sequential page downloader used by CLI, headless server, and desktop UI.

use crate::{connector, mangadex};
use anyhow::{ensure, Context, Result};
use reqwest::{header, Client, StatusCode, Url};
use std::{path::Path, time::Duration};
use tokio::fs;

const MAX_PAGE_RETRIES: u8 = 3;

#[derive(Clone, Copy, Debug)]
pub struct DownloadOptions<'a> {
    pub provider_label: &'a str,
    pub referer: &'a str,
    pub origin: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub delay: Duration,
    pub delay_first_page: bool,
}

/// Fetch a single page response, retrying on HTTP 429 (respecting `Retry-After`)
/// and transient 502/503/504 gateway errors with exponential backoff.
async fn fetch_page_with_retry(
    client: &Client,
    page: &Url,
    page_number: usize,
    options: &DownloadOptions<'_>,
) -> Result<reqwest::Response> {
    let mut attempt = 0u8;
    loop {
        let mut request = client.get(page.clone());
        if !options.referer.is_empty() {
            request = request.header(header::REFERER, options.referer);
        }
        if let Some(origin) = options.origin {
            request = request.header(header::ORIGIN, origin);
        }
        if let Some(user_agent) = options.user_agent {
            request = request.header(header::USER_AGENT, user_agent);
        }
        let response = request
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| {
                format!(
                    "request {} page {} from {}",
                    options.provider_label,
                    page_number,
                    redacted_url(page)
                )
            })?;
        let status = response.status();
        if (status == StatusCode::TOO_MANY_REQUESTS
            || matches!(
                status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ))
            && attempt < MAX_PAGE_RETRIES
        {
            let wait = if status == StatusCode::TOO_MANY_REQUESTS {
                if response.headers().contains_key(header::RETRY_AFTER) {
                    mangadex::retry_after_delay(response.headers())
                } else {
                    Duration::from_secs(5 * (1u64 << attempt))
                }
            } else {
                Duration::from_secs(2 * (1u64 << attempt))
            };
            tokio::time::sleep(wait.max(options.delay)).await;
            attempt += 1;
            continue;
        }
        return response
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .with_context(|| {
                format!(
                    "{} page {} returned an HTTP error from {}",
                    options.provider_label,
                    page_number,
                    redacted_url(page)
                )
            });
    }
}

pub async fn download_pages(
    client: &Client,
    pages: &[Url],
    target_dir: &Path,
    options: &DownloadOptions<'_>,
    mut on_progress: impl FnMut(usize, usize, &Path),
) -> Result<()> {
    let total = pages.len();
    for (index, page) in pages.iter().enumerate() {
        if !options.delay.is_zero() && (index > 0 || options.delay_first_page) {
            tokio::time::sleep(options.delay).await;
        }
        let response = fetch_page_with_retry(client, page, index + 1, options).await?;
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        ensure!(
            !content_type.starts_with("text/html"),
            "{} returned HTML at page {} (possible site verification)",
            options.provider_label,
            index + 1
        );
        let bytes = response
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| {
                format!(
                    "read {} page {} from {}",
                    options.provider_label,
                    index + 1,
                    redacted_url(page)
                )
            })?;
        ensure!(
            !bytes.is_empty(),
            "empty {} page {}",
            options.provider_label,
            index + 1
        );
        let extension = connector::image_extension_from_content(page, &content_type, &bytes)
            .with_context(|| {
                format!(
                    "could not determine {} image format",
                    options.provider_label
                )
            })?;
        // Kagane serves JPEG XL by default, a format almost no CBZ consumer can
        // display. Convert those pages so the archive works everywhere; a
        // conversion failure keeps the original bytes instead of losing a page.
        let mut transcoded = None;
        if crate::media::needs_transcode(extension) {
            match crate::media::transcode_page(&bytes) {
                Ok(page) => transcoded = Some(page),
                Err(error) => eprintln!(
                    "{} page {} kept as .{extension}: conversion failed ({error})",
                    options.provider_label,
                    index + 1
                ),
            }
        }
        let (payload, extension): (&[u8], &str) = match transcoded.as_ref() {
            Some((encoded, transcoded_extension)) => (encoded.as_slice(), *transcoded_extension),
            None => (bytes.as_ref(), extension),
        };
        let path = target_dir.join(format!("{:03}.{extension}", index + 1));
        fs::write(&path, payload)
            .await
            .with_context(|| format!("write {}", path.display()))?;
        on_progress(index + 1, total, &path);
    }
    Ok(())
}

fn redacted_url(url: &Url) -> String {
    let mut sanitized = url.clone();
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    sanitized.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_url_strips_query_and_fragment() {
        let url =
            Url::parse("https://cdn.kagane.moe/original/series/page.jxl?token=secret-token#frag")
                .unwrap();
        let redacted = redacted_url(&url);
        assert_eq!(redacted, "https://cdn.kagane.moe/original/series/page.jxl");
        assert!(!redacted.contains("secret-token"));
        assert!(!redacted.contains("token="));
    }

    #[tokio::test]
    async fn download_pages_retries_on_429_and_succeeds() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Minimal valid PNG signature + IHDR/IEND bytes (detected by magic bytes)
        let png_bytes: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R',
        ];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_server = Arc::clone(&attempts);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let attempt = attempts_server.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    socket.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png_bytes.len()
                    );
                    socket.write_all(header.as_bytes()).await.unwrap();
                    socket.write_all(png_bytes).await.unwrap();
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let client = Client::new();
        let page = Url::parse(&format!("http://{addr}/page.png")).unwrap();
        let options = DownloadOptions {
            provider_label: "MangaDex",
            referer: "",
            origin: None,
            user_agent: None,
            delay: Duration::ZERO,
            delay_first_page: false,
        };
        let mut reported = 0usize;
        download_pages(&client, &[page], dir.path(), &options, |done, total, _| {
            assert_eq!(total, 1);
            reported = done;
        })
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(reported, 1);
        assert!(dir.path().join("001.png").is_file());
    }
}
