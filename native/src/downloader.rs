//! Shared sequential page downloader used by CLI, headless server, and desktop UI.

use crate::connector;
use anyhow::{ensure, Context, Result};
use reqwest::{header, Client, Url};
use std::{path::Path, time::Duration};
use tokio::fs;

#[derive(Clone, Copy, Debug)]
pub struct DownloadOptions<'a> {
    pub provider_label: &'a str,
    pub referer: &'a str,
    pub origin: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub delay: Duration,
    pub delay_first_page: bool,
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
        let mut request = client
            .get(page.clone())
            .header(header::REFERER, options.referer);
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
                    index + 1,
                    redacted_url(page)
                )
            })?
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .with_context(|| {
                format!(
                    "{} page {} returned an HTTP error from {}",
                    options.provider_label,
                    index + 1,
                    redacted_url(page)
                )
            })?;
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
        let path = target_dir.join(format!("{:03}.{extension}", index + 1));
        fs::write(&path, &bytes)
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
}
