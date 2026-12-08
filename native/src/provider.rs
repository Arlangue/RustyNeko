//! Stable identifiers and URL validation shared by manga sources.

use clap::ValueEnum;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    #[serde(rename = "weebcentral", alias = "weeb_central")]
    #[value(name = "weebcentral")]
    WeebCentral,
    #[serde(rename = "mangadex", alias = "manga_dex")]
    #[value(name = "mangadex")]
    MangaDex,
    #[serde(rename = "mangapill", alias = "manga_pill")]
    #[value(name = "mangapill")]
    MangaPill,
    #[serde(rename = "mangadot", alias = "manga_dot")]
    #[value(name = "mangadot")]
    MangaDot,
}

impl Provider {
    pub fn default_request_delay_ms(self) -> u64 {
        match self {
            Self::WeebCentral => 2_500,
            Self::MangaDex => 1_600,
            Self::MangaPill | Self::MangaDot => 1_200,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::WeebCentral => "weebcentral",
            Self::MangaDex => "mangadex",
            Self::MangaPill => "mangapill",
            Self::MangaDot => "mangadot",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::WeebCentral => "WeebCentral",
            Self::MangaDex => "MangaDex",
            Self::MangaPill => "MangaPill",
            Self::MangaDot => "MangaDot",
        }
    }

    #[cfg(feature = "gui")]
    pub fn favicon_url(self) -> &'static str {
        match self {
            Self::WeebCentral => "https://www.google.com/s2/favicons?domain=weebcentral.com&sz=32",
            Self::MangaDex => "https://www.google.com/s2/favicons?domain=mangadex.org&sz=32",
            Self::MangaPill => "https://www.google.com/s2/favicons?domain=mangapill.com&sz=32",
            Self::MangaDot => "https://www.google.com/s2/favicons?domain=mangadot.to&sz=32",
        }
    }

    pub fn from_series_url(raw: &str) -> Option<Self> {
        let url = Url::parse(raw).ok()?;
        if url.scheme() != "https" {
            return None;
        }
        match url.host_str()? {
            "weebcentral.com" if crate::connector::series_id_from_url(&url).is_some() => {
                Some(Self::WeebCentral)
            }
            "mangadex.org" if series_path_id(&url, "title").is_some() => Some(Self::MangaDex),
            "mangapill.com" if manga_pill_series_id(&url).is_some() => Some(Self::MangaPill),
            host if mangadot_host(host) && manga_dot_series_id(&url).is_some() => {
                Some(Self::MangaDot)
            }
            _ => None,
        }
    }

    pub fn series_id_from_url(self, url: &Url) -> Option<String> {
        match self {
            Self::WeebCentral if url.host_str() == Some("weebcentral.com") => {
                crate::connector::series_id_from_url(url)
            }
            Self::MangaDex if url.scheme() == "https" && url.host_str() == Some("mangadex.org") => {
                series_path_id(url, "title")
            }
            Self::MangaPill if url.host_str() == Some("mangapill.com") => manga_pill_series_id(url),
            Self::MangaDot
                if url.scheme() == "https" && url.host_str().is_some_and(mangadot_host) =>
            {
                manga_dot_series_id(url)
            }
            _ => None,
        }
    }

    /// Accept chapter markers from either the desktop or web library.
    pub fn chapter_marker(self, raw: &str) -> String {
        Url::parse(raw)
            .ok()
            .and_then(|url| self.chapter_id_from_url(&url))
            .unwrap_or_else(|| raw.to_owned())
    }

    pub fn chapter_id_from_url(self, url: &Url) -> Option<String> {
        match self {
            Self::WeebCentral if url.host_str() == Some("weebcentral.com") => {
                crate::connector::chapter_id_from_url(url)
            }
            Self::MangaDex if url.scheme() == "https" && url.host_str() == Some("mangadex.org") => {
                series_path_id(url, "chapter")
            }
            Self::MangaPill
                if url.scheme() == "https" && url.host_str() == Some("mangapill.com") =>
            {
                let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
                if segments.next()? != "chapters" {
                    return None;
                }
                let id = segments.next()?;
                (!id.is_empty()
                    && id.bytes().any(|byte| byte.is_ascii_digit())
                    && id.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-'))
                .then(|| id.to_owned())
            }
            Self::MangaDot
                if url.scheme() == "https" && url.host_str().is_some_and(mangadot_host) =>
            {
                manga_dot_chapter_id(url)
            }
            _ => None,
        }
    }
}

fn mangadot_host(host: &str) -> bool {
    matches!(host, "mangadot.net" | "mangadot.to")
}

fn manga_dot_series_id(url: &Url) -> Option<String> {
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    if segments.next()? != "manga" {
        return None;
    }
    let id = segments.next()?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
}

fn manga_dot_chapter_id(url: &Url) -> Option<String> {
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    if !matches!(segments.next()?, "chapter" | "volume") {
        return None;
    }
    let id = segments.next()?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
}

impl fmt::Display for Provider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.id())
    }
}

/// Skip unsupported sources in saved lists while still validating supported entries.
pub fn decode_saved_series<T: serde::de::DeserializeOwned>(
    mut entries: Vec<serde_json::Value>,
    provider_path: &str,
) -> serde_json::Result<(Vec<T>, usize)> {
    let total = entries.len();
    entries.retain(|entry| match entry.pointer(provider_path) {
        Some(value @ serde_json::Value::String(_)) => Provider::deserialize(value).is_ok(),
        _ => true,
    });
    let unsupported = total - entries.len();
    let series = serde_json::from_value(serde_json::Value::Array(entries))?;
    Ok((series, unsupported))
}

fn series_path_id(url: &Url, resource: &str) -> Option<String> {
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    if segments.next()? != resource {
        return None;
    }
    let id = segments.next()?;
    if !is_uuid(id) {
        return None;
    }
    Some(id.to_ascii_lowercase())
}

fn manga_pill_series_id(url: &Url) -> Option<String> {
    if url.scheme() != "https" || url.host_str() != Some("mangapill.com") {
        return None;
    }
    let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    if segments.next()? != "manga" {
        return None;
    }
    let id = segments.next()?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_mangadot_series_and_chapters() {
        assert_eq!(
            Provider::from_series_url("https://mangadot.net/manga/123/berserk"),
            Some(Provider::MangaDot)
        );
        assert_eq!(
            Provider::from_series_url("https://mangadot.to/manga/123"),
            Some(Provider::MangaDot)
        );
        assert_eq!(
            Provider::MangaDot.chapter_id_from_url(
                &Url::parse("https://mangadot.net/chapter/456?source=official").unwrap()
            ),
            Some("456".to_owned())
        );
    }

    #[test]
    fn rejects_lookalike_domains_and_invalid_provider_paths() {
        assert_eq!(
            Provider::from_series_url("https://notmangadot.net/manga/123"),
            None
        );
        assert_eq!(
            Provider::from_series_url("https://mangadot.net/manga/not-numeric"),
            None
        );
        assert_eq!(
            Provider::MangaDot
                .chapter_id_from_url(&Url::parse("https://mangadot.net/chapter/nope").unwrap()),
            None
        );
    }
}
