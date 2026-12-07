//! Import of the legacy HakuNeko JSON bookmark format.

use crate::provider::Provider;
use anyhow::{ensure, Context, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_BOOKMARKS: usize = 10_000;

#[derive(Clone, Debug)]
pub struct ImportedBookmark {
    pub title: String,
    pub provider: Provider,
    pub url: String,
}

#[derive(Default)]
pub struct ImportReport {
    pub bookmarks: Vec<ImportedBookmark>,
    pub unsupported: usize,
    pub unsupported_connectors: BTreeMap<String, usize>,
    pub duplicates: usize,
}

#[derive(Serialize, Deserialize)]
struct LegacyBookmark {
    title: LegacyTitle,
    key: LegacyKey,
}

#[derive(Serialize, Deserialize)]
struct LegacyTitle {
    connector: String,
    manga: String,
}

#[derive(Serialize, Deserialize)]
struct LegacyKey {
    connector: String,
    manga: String,
}

#[allow(dead_code)]
pub fn export_hakuneko_bookmarks(bookmarks: &[ImportedBookmark]) -> Result<Vec<u8>> {
    let rows: Vec<LegacyBookmark> = bookmarks
        .iter()
        .map(|entry| {
            let connector_id = match entry.provider {
                Provider::WeebCentral => "weebcentral",
                Provider::MangaDex => "mangadex",
                Provider::MangaPill => "mangapill",
                Provider::Kagane => "kagane",
                Provider::MangaDot => "mangadot",
            };
            let manga_key = Url::parse(&entry.url)
                .ok()
                .and_then(|url| {
                    if entry.provider == Provider::MangaDex {
                        entry.provider.series_id_from_url(&url)
                    } else {
                        Some(url.path().to_owned())
                    }
                })
                .unwrap_or_else(|| entry.url.clone());
            LegacyBookmark {
                title: LegacyTitle {
                    connector: entry.provider.label().to_owned(),
                    manga: entry.title.clone(),
                },
                key: LegacyKey {
                    connector: connector_id.to_owned(),
                    manga: manga_key,
                },
            }
        })
        .collect();
    serde_json::to_vec_pretty(&rows).context("serialize HakuNeko bookmarks")
}

pub fn parse_hakuneko_bookmarks(bytes: &[u8]) -> Result<ImportReport> {
    ensure!(
        bytes.len() <= MAX_FILE_BYTES,
        "bookmark file is larger than 10 MiB"
    );
    let rows: Vec<LegacyBookmark> =
        serde_json::from_slice(bytes).context("file is not a HakuNeko JSON bookmark list")?;
    ensure!(rows.len() <= MAX_BOOKMARKS, "bookmark list is too large");

    let mut report = ImportReport::default();
    let mut seen = HashSet::new();
    for row in rows {
        let Some(provider) = provider_from_legacy_id(&row.key.connector) else {
            mark_unsupported(&mut report, &row.title.connector, &row.key.connector);
            continue;
        };
        let Some(url) = legacy_series_url(provider, &row.key.manga) else {
            mark_unsupported(&mut report, &row.title.connector, &row.key.connector);
            continue;
        };
        let title = row.title.manga.trim();
        if title.is_empty() || title.len() > 500 {
            mark_unsupported(&mut report, &row.title.connector, &row.key.connector);
            continue;
        }
        let key = (
            provider,
            provider.series_id_from_url(&url).unwrap_or_default(),
        );
        if key.1.is_empty() {
            mark_unsupported(&mut report, &row.title.connector, &row.key.connector);
            continue;
        }
        if !seen.insert(key) {
            report.duplicates += 1;
            continue;
        }
        report.bookmarks.push(ImportedBookmark {
            title: title.to_owned(),
            provider,
            url: url.to_string(),
        });
    }
    Ok(report)
}

fn mark_unsupported(report: &mut ImportReport, title_connector: &str, key_connector: &str) {
    report.unsupported += 1;
    let label = if title_connector.trim().is_empty() {
        key_connector.trim()
    } else {
        title_connector.trim()
    };
    let label = if label.is_empty() { "Unknown" } else { label };
    *report
        .unsupported_connectors
        .entry(label.to_owned())
        .or_default() += 1;
}

fn provider_from_legacy_id(connector: &str) -> Option<Provider> {
    let normalized = connector
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    match normalized.as_str() {
        "weebcentral" => Some(Provider::WeebCentral),
        "mangadex" => Some(Provider::MangaDex),
        "mangapill" => Some(Provider::MangaPill),
        "kagane" | "kaganemoe" => Some(Provider::Kagane),
        "mangadot" | "mangadotnet" => Some(Provider::MangaDot),
        _ => None,
    }
}

fn legacy_series_url(provider: Provider, key: &str) -> Option<Url> {
    match provider {
        Provider::WeebCentral => {
            let base = Url::parse("https://weebcentral.com/").ok()?;
            let url = Url::parse(key).or_else(|_| base.join(key)).ok()?;
            (url.scheme() == "https" && provider.series_id_from_url(&url).is_some()).then_some(url)
        }
        Provider::MangaDex => {
            let base = Url::parse("https://mangadex.org/").ok()?;
            if is_uuid(key) {
                return base.join(&format!("title/{key}")).ok();
            }
            let url = Url::parse(key).or_else(|_| base.join(key)).ok()?;
            (provider.series_id_from_url(&url).is_some()).then_some(url)
        }
        Provider::MangaPill => {
            let base = Url::parse("https://mangapill.com/").ok()?;
            let url = Url::parse(key).or_else(|_| base.join(key)).ok()?;
            (url.scheme() == "https" && provider.series_id_from_url(&url).is_some()).then_some(url)
        }
        Provider::Kagane => {
            let base = Url::parse("https://kagane.moe/").ok()?;
            let relative = if is_uuid(key) {
                format!("series/{key}")
            } else {
                key.to_owned()
            };
            let url = Url::parse(key).or_else(|_| base.join(&relative)).ok()?;
            (provider.series_id_from_url(&url).is_some()).then_some(url)
        }
        Provider::MangaDot => {
            let base = Url::parse("https://mangadot.net/").ok()?;
            let relative = if key.bytes().all(|byte| byte.is_ascii_digit()) && !key.is_empty() {
                format!("manga/{key}")
            } else {
                key.to_owned()
            };
            let url = Url::parse(key).or_else(|_| base.join(&relative)).ok()?;
            (provider.series_id_from_url(&url).is_some()).then_some(url)
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_kagane_and_mangadot_bookmarks_from_legacy_keys() {
        let input = br#"[
            {"title":{"connector":"Kagane","manga":"Series A"},"key":{"connector":"Kagane","manga":"123e4567-e89b-12d3-a456-426614174000"}},
            {"title":{"connector":"MangaDot","manga":"Series B"},"key":{"connector":"MangaDot","manga":"115"}}
        ]"#;
        let report = parse_hakuneko_bookmarks(input).unwrap();
        assert_eq!(report.bookmarks.len(), 2);
        assert_eq!(report.bookmarks[0].provider, Provider::Kagane);
        assert_eq!(
            report.bookmarks[0].url,
            "https://kagane.moe/series/123e4567-e89b-12d3-a456-426614174000"
        );
        assert_eq!(report.bookmarks[1].provider, Provider::MangaDot);
        assert_eq!(report.bookmarks[1].url, "https://mangadot.net/manga/115");
    }

    #[test]
    fn rejects_insecure_http_urls_for_weebcentral_and_mangapill() {
        let input = br#"[
            {"title":{"connector":"WeebCentral","manga":"Series A"},"key":{"connector":"WeebCentral","manga":"http://weebcentral.com/series/01J76XY7E9/example"}},
            {"title":{"connector":"MangaPill","manga":"Series B"},"key":{"connector":"MangaPill","manga":"http://mangapill.com/manga/123/example"}}
        ]"#;
        let report = parse_hakuneko_bookmarks(input).unwrap();
        assert!(report.bookmarks.is_empty());
        assert_eq!(report.unsupported, 2);
    }

    #[test]
    fn exports_and_reimports_hakuneko_bookmarks_roundtrip() {
        let items = vec![
            ImportedBookmark {
                title: "GALAXIAS".into(),
                provider: Provider::WeebCentral,
                url: "https://weebcentral.com/series/01J76XYHG2EQ1BDMECZRFSKAY6/GALAXIAS".into(),
            },
            ImportedBookmark {
                title: "Made in Abyss".into(),
                provider: Provider::MangaDex,
                url: "https://mangadex.org/title/123e4567-e89b-12d3-a456-426614174000".into(),
            },
        ];
        let exported = export_hakuneko_bookmarks(&items).unwrap();
        let report = parse_hakuneko_bookmarks(&exported).unwrap();
        assert_eq!(report.bookmarks.len(), 2);
        assert_eq!(report.bookmarks[0].title, "GALAXIAS");
        assert_eq!(report.bookmarks[1].provider, Provider::MangaDex);
    }
}
