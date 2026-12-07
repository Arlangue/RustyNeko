//! Pure-Rust Mihon / Tachiyomi compatibility:
//! - Reads Keiyoushi-compatible extension repository indexes (`index.pb` and
//!   legacy `index.min.json`) without any JVM or Android runtime.
//! - Imports `.tachibk` / `.proto.gz` library backups into native RustyNeko
//!   bookmarks for supported manga providers.

use crate::provider::Provider;
use anyhow::{bail, ensure, Context, Result};
use flate2::read::GzDecoder;
use reqwest::{redirect, Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    net::IpAddr,
    time::Duration,
};

pub const KEIYOUSHI_INDEX_PB_URL: &str =
    "https://github.com/keiyoushi/extensions/raw/repo/index.pb";

const MAX_REPO_BYTES: usize = 16 * 1024 * 1024;
const MAX_REPO_EXTENSIONS: usize = 50_000;
const MAX_EXTENSION_SOURCES: usize = 1_000;
const MAX_BACKUP_COMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const MAX_BACKUP_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
const MAX_BACKUP_MANGA: usize = 50_000;
const MAX_BACKUP_SOURCES: usize = 10_000;
const MAX_PROTO_DEPTH: usize = 16;

#[derive(Clone, Debug, Serialize)]
pub struct MihonSourceEntry {
    pub id: i64,
    pub name: String,
    pub lang: String,
    pub base_url: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct MihonExtension {
    pub name: String,
    pub pkg: String,
    pub apk: String,
    pub lang: String,
    pub version: String,
    pub code: i64,
    pub nsfw: bool,
    pub sources: Vec<MihonSourceEntry>,
    pub native_provider: Option<Provider>,
}

impl MihonExtension {
    pub fn matches_query(&self, needle: &str) -> bool {
        needle.is_empty()
            || self.name.to_ascii_lowercase().contains(needle)
            || self.pkg.to_ascii_lowercase().contains(needle)
            || self
                .sources
                .iter()
                .any(|source| source.name.to_ascii_lowercase().contains(needle))
    }
}

#[derive(Clone, Debug)]
pub struct ImportedMihonBookmark {
    pub title: String,
    pub provider: Provider,
    pub url: String,
    pub cover_url: Option<String>,
}

#[derive(Default)]
pub struct TachibkImportReport {
    pub bookmarks: Vec<ImportedMihonBookmark>,
    pub unsupported: usize,
    pub unsupported_sources: BTreeMap<String, usize>,
    pub duplicates: usize,
}

#[derive(Deserialize)]
struct LegacyJsonExtension {
    name: String,
    pkg: String,
    apk: String,
    lang: String,
    code: i64,
    version: String,
    #[serde(default)]
    nsfw: i64,
    #[serde(default)]
    sources: Vec<LegacyJsonSource>,
}

#[derive(Deserialize)]
struct LegacyJsonSource {
    name: String,
    lang: String,
    #[serde(default)]
    id: String,
    #[serde(default, rename = "baseUrl")]
    base_url: String,
}

/// Validate that a Mihon extension repository URL uses HTTPS and an allowlisted GitHub host.
fn validate_repo_url(url: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "https",
        "Mihon repository URL must use HTTPS"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Mihon repository URL must not contain credentials"
    );
    let host = url
        .host_str()
        .context("Mihon repository URL missing host")?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_disallowed_ip(ip) {
            bail!("Mihon repository URL cannot target private or local IP addresses");
        }
        bail!("Mihon repository URL host is not allowlisted");
    }
    ensure!(
        matches!(
            host.to_ascii_lowercase().as_str(),
            "github.com" | "raw.githubusercontent.com"
        ),
        "Mihon repository host must be github.com or raw.githubusercontent.com"
    );
    Ok(())
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

/// Fetch and parse a Mihon extension repository (`index.pb` or `index.min.json`).
pub async fn fetch_extension_repo(repo_url: Option<&str>) -> Result<Vec<MihonExtension>> {
    let raw_url = repo_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(KEIYOUSHI_INDEX_PB_URL);
    let url = Url::parse(raw_url).context("parse Mihon repository URL")?;
    validate_repo_url(&url)?;

    let repo_client = Client::builder()
        .user_agent("Mozilla/5.0 (compatible; RustyNeko/0.1)")
        .timeout(Duration::from_secs(30))
        .redirect(redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if let Err(err) = validate_repo_url(attempt.url()) {
                attempt.error(err)
            } else {
                attempt.follow()
            }
        }))
        .build()
        .context("build Mihon repository HTTP client")?;

    let mut response = repo_client
        .get(url.clone())
        .send()
        .await
        .context("fetch Mihon extension repository")?
        .error_for_status()
        .context("Mihon extension repository returned HTTP error")?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_REPO_BYTES as u64)
    {
        bail!("Mihon repository index exceeds 16 MiB");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read Mihon extension repository")?
    {
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= MAX_REPO_BYTES,
            "Mihon repository index exceeds 16 MiB"
        );
        bytes.extend_from_slice(&chunk);
    }

    if url.path().ends_with(".json") {
        parse_index_json(&bytes)
    } else {
        parse_index_pb(&bytes)
    }
}

/// Parse a binary `index.pb` (optionally gzip-compressed) into extension entries.
pub fn parse_index_pb(raw: &[u8]) -> Result<Vec<MihonExtension>> {
    let decoded = maybe_gunzip(raw, MAX_REPO_BYTES)?;
    let mut index = ProtoReader::new(&decoded, 0);
    // Keiyoushi index.proto puts the inline ExtensionList in field 101.
    while let Some((field, wire)) = index.next_field()? {
        match (field, wire) {
            (101, WireType::LengthDelimited) => {
                return parse_extension_list(index.read_bytes()?, IndexFormat::V2);
            }
            (102, WireType::LengthDelimited) => {
                bail!("Mihon repository index points to a separate extension list");
            }
            _ => index.skip(wire)?,
        }
    }
    parse_extension_list(&decoded, IndexFormat::Flat)
}

#[derive(Clone, Copy)]
enum IndexFormat {
    V2,
    Flat,
}

fn parse_extension_list(bytes: &[u8], format: IndexFormat) -> Result<Vec<MihonExtension>> {
    let mut extensions = Vec::new();
    let depth = usize::from(matches!(format, IndexFormat::V2));
    let mut reader = ProtoReader::new(bytes, depth);
    while let Some((field, wire)) = reader.next_field()? {
        if field == 1 && wire == WireType::LengthDelimited {
            ensure!(
                extensions.len() < MAX_REPO_EXTENSIONS,
                "Mihon repository extension count exceeds safety limit"
            );
            let chunk = reader.read_bytes()?;
            extensions.push(parse_extension_proto(chunk, depth + 1, format)?);
        } else {
            reader.skip(wire)?;
        }
    }
    Ok(extensions)
}

pub fn parse_index_json(bytes: &[u8]) -> Result<Vec<MihonExtension>> {
    let rows: Vec<LegacyJsonExtension> =
        serde_json::from_slice(bytes).context("parse Mihon index.min.json")?;
    ensure!(
        rows.len() <= MAX_REPO_EXTENSIONS,
        "Mihon repository extension count exceeds safety limit"
    );
    Ok(rows
        .into_iter()
        .map(|row| {
            let sources = row
                .sources
                .into_iter()
                .map(|src| MihonSourceEntry {
                    id: src.id.parse::<i64>().unwrap_or(0),
                    name: src.name,
                    lang: src.lang,
                    base_url: src.base_url,
                })
                .collect::<Vec<_>>();
            let native_provider = detect_native_provider(&row.name, &row.pkg, &sources);
            MihonExtension {
                name: row.name,
                pkg: row.pkg,
                apk: row.apk,
                lang: row.lang,
                version: row.version,
                code: row.code,
                nsfw: row.nsfw != 0,
                sources,
                native_provider,
            }
        })
        .collect())
}

/// Parse a Mihon / Tachiyomi `.tachibk` (`.proto.gz`) backup into native bookmarks.
pub fn parse_tachibk_backup(bytes: &[u8]) -> Result<TachibkImportReport> {
    ensure!(
        bytes.len() <= MAX_BACKUP_COMPRESSED_BYTES,
        "Mihon backup file is larger than 16 MiB"
    );
    let raw = maybe_gunzip(bytes, MAX_BACKUP_DECOMPRESSED_BYTES)?;
    let mut reader = ProtoReader::new(&raw, 0);

    let mut raw_mangas = Vec::new();
    let mut source_names: HashMap<i64, String> = HashMap::new();

    while let Some((field, wire)) = reader.next_field()? {
        match (field, wire) {
            (1, WireType::LengthDelimited) => {
                ensure!(
                    raw_mangas.len() < MAX_BACKUP_MANGA,
                    "Mihon backup manga count exceeds safety limit"
                );
                raw_mangas.push(parse_backup_manga(reader.read_bytes()?, 1)?);
            }
            (100 | 101, WireType::LengthDelimited) => {
                if let Some((id, name)) = parse_backup_source(reader.read_bytes()?, 1)? {
                    if source_names.len() < MAX_BACKUP_SOURCES {
                        source_names.entry(id).or_insert(name);
                    }
                }
            }
            _ => reader.skip(wire)?,
        }
    }

    let mut report = TachibkImportReport::default();
    let mut seen = HashSet::new();

    for manga in raw_mangas {
        let source_label = source_names
            .get(&manga.source)
            .cloned()
            .unwrap_or_else(|| format!("Mihon source {}", manga.source));
        let Some((provider, series_url)) = resolve_backup_series(
            source_names.get(&manga.source).map(String::as_str),
            &manga.url,
        ) else {
            mark_unsupported(&mut report, &source_label);
            continue;
        };
        let title = manga.title.trim();
        if title.is_empty() || title.len() > 500 {
            mark_unsupported(&mut report, &source_label);
            continue;
        }
        let Some(series_id) = provider.series_id_from_url(&series_url) else {
            mark_unsupported(&mut report, &source_label);
            continue;
        };
        if !seen.insert((provider, series_id)) {
            report.duplicates += 1;
            continue;
        }
        let cover_url = if provider == Provider::MangaDex {
            None
        } else {
            Url::parse(&manga.thumbnail_url)
                .ok()
                .filter(|url| url.scheme() == "https")
                .map(|url| url.to_string())
        };
        report.bookmarks.push(ImportedMihonBookmark {
            title: title.to_owned(),
            provider,
            url: series_url.to_string(),
            cover_url,
        });
    }

    Ok(report)
}

fn mark_unsupported(report: &mut TachibkImportReport, label: &str) {
    report.unsupported += 1;
    let clean = label.trim();
    let key = if clean.is_empty() { "Unknown" } else { clean };
    *report
        .unsupported_sources
        .entry(key.to_owned())
        .or_default() += 1;
}

fn detect_native_provider(name: &str, pkg: &str, sources: &[MihonSourceEntry]) -> Option<Provider> {
    let candidates = std::iter::once(name)
        .chain(std::iter::once(pkg))
        .chain(sources.iter().map(|src| src.name.as_str()))
        .chain(sources.iter().map(|src| src.base_url.as_str()));

    for candidate in candidates {
        let normalized = candidate
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>();
        if normalized.contains("weebcentral") {
            return Some(Provider::WeebCentral);
        }
        if normalized.contains("mangadex") {
            return Some(Provider::MangaDex);
        }
        if normalized.contains("mangapill") {
            return Some(Provider::MangaPill);
        }
        if normalized.contains("mangadot") {
            return Some(Provider::MangaDot);
        }
    }
    None
}

fn resolve_backup_series(source_name: Option<&str>, raw_url: &str) -> Option<(Provider, Url)> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") {
        let provider = Provider::from_series_url(trimmed)?;
        let parsed = Url::parse(trimmed).ok()?;
        return Some((provider, parsed));
    }

    let provider = source_name.and_then(|name| detect_native_provider(name, name, &[]))?;
    let base = match provider {
        Provider::WeebCentral => "https://weebcentral.com/",
        Provider::MangaDex => "https://mangadex.org/",
        Provider::MangaPill => "https://mangapill.com/",
        Provider::MangaDot => "https://mangadot.net/",
    };
    let base_url = Url::parse(base).ok()?;
    let candidate = if provider == Provider::MangaDex && trimmed.starts_with("/manga/") {
        let id = trimmed.trim_start_matches("/manga/").trim_matches('/');
        base_url.join(&format!("title/{id}")).ok()?
    } else {
        base_url.join(trimmed).ok()?
    };
    provider
        .series_id_from_url(&candidate)
        .map(|_| (provider, candidate))
}

struct RawBackupManga {
    source: i64,
    url: String,
    title: String,
    thumbnail_url: String,
}

fn parse_extension_proto(
    bytes: &[u8],
    depth: usize,
    format: IndexFormat,
) -> Result<MihonExtension> {
    let mut reader = ProtoReader::new(bytes, depth);
    let mut name = String::new();
    let mut pkg = String::new();
    let mut apk = String::new();
    let mut lang = String::new();
    let mut code = 0i64;
    let mut version = String::new();
    let mut nsfw = false;
    let mut sources = Vec::new();

    while let Some((field, wire)) = reader.next_field()? {
        match (format, field, wire) {
            (_, 1, WireType::LengthDelimited) => name = reader.read_string()?,
            (_, 2, WireType::LengthDelimited) => pkg = reader.read_string()?,
            (IndexFormat::V2, 3, WireType::LengthDelimited) => {
                let mut resources = ProtoReader::new(reader.read_bytes()?, depth + 1);
                while let Some((field, wire)) = resources.next_field()? {
                    if field == 1 && wire == WireType::LengthDelimited {
                        let url = resources.read_string()?;
                        apk = url.rsplit('/').next().unwrap_or("").to_owned();
                    } else {
                        resources.skip(wire)?;
                    }
                }
            }
            (IndexFormat::Flat, 3, WireType::LengthDelimited) => apk = reader.read_string()?,
            (IndexFormat::Flat, 4, WireType::LengthDelimited) => lang = reader.read_string()?,
            (_, 5, WireType::Varint) => code = reader.read_varint()? as i64,
            (_, 6, WireType::LengthDelimited) => version = reader.read_string()?,
            (IndexFormat::V2, 7, WireType::Varint) => nsfw = reader.read_varint()? >= 2,
            (IndexFormat::Flat, 7, WireType::Varint) => nsfw = reader.read_varint()? != 0,
            (IndexFormat::V2, 8, WireType::LengthDelimited)
            | (IndexFormat::Flat, 9, WireType::LengthDelimited) => {
                ensure!(
                    sources.len() < MAX_EXTENSION_SOURCES,
                    "Mihon extension source count exceeds safety limit"
                );
                sources.push(parse_source_proto(reader.read_bytes()?, depth + 1, format)?);
            }
            _ => reader.skip(wire)?,
        }
    }

    if matches!(format, IndexFormat::V2) {
        lang = pkg
            .split_once(".extension.")
            .and_then(|(_, suffix)| suffix.split_once('.'))
            .map(|(lang, _)| lang)
            .or_else(|| {
                let first = sources.first()?.lang.as_str();
                Some(if sources.iter().all(|source| source.lang == first) {
                    first
                } else {
                    "all"
                })
            })
            .unwrap_or_default()
            .to_owned();
    }
    let native_provider = detect_native_provider(&name, &pkg, &sources);
    Ok(MihonExtension {
        name,
        pkg,
        apk,
        lang,
        version,
        code,
        nsfw,
        sources,
        native_provider,
    })
}

fn parse_source_proto(bytes: &[u8], depth: usize, format: IndexFormat) -> Result<MihonSourceEntry> {
    let mut reader = ProtoReader::new(bytes, depth);
    let mut name = String::new();
    let mut lang = String::new();
    let mut id = 0i64;
    let mut base_url = String::new();

    while let Some((field, wire)) = reader.next_field()? {
        match (format, field, wire) {
            (IndexFormat::V2, 1, WireType::Varint) | (IndexFormat::Flat, 3, WireType::Varint) => {
                id = reader.read_varint()? as i64;
            }
            (IndexFormat::V2, 2, WireType::LengthDelimited)
            | (IndexFormat::Flat, 1, WireType::LengthDelimited) => name = reader.read_string()?,
            (IndexFormat::V2, 3, WireType::LengthDelimited)
            | (IndexFormat::Flat, 2, WireType::LengthDelimited) => lang = reader.read_string()?,
            (_, 4, WireType::LengthDelimited) => base_url = reader.read_string()?,
            _ => reader.skip(wire)?,
        }
    }
    Ok(MihonSourceEntry {
        id,
        name,
        lang,
        base_url,
    })
}

fn parse_backup_source(bytes: &[u8], depth: usize) -> Result<Option<(i64, String)>> {
    let mut reader = ProtoReader::new(bytes, depth);
    let mut name = String::new();
    let mut source_id = None;
    while let Some((field, wire)) = reader.next_field()? {
        match (field, wire) {
            (1, WireType::LengthDelimited) => name = reader.read_string()?,
            (2, WireType::Varint) => source_id = Some(reader.read_varint()? as i64),
            _ => reader.skip(wire)?,
        }
    }
    Ok(source_id.map(|id| (id, name)))
}

fn parse_backup_manga(bytes: &[u8], depth: usize) -> Result<RawBackupManga> {
    let mut reader = ProtoReader::new(bytes, depth);
    let mut source = 0i64;
    let mut url = String::new();
    let mut title = String::new();
    let mut thumbnail_url = String::new();
    while let Some((field, wire)) = reader.next_field()? {
        match (field, wire) {
            (1, WireType::Varint) => source = reader.read_varint()? as i64,
            (2, WireType::LengthDelimited) => url = reader.read_string()?,
            (3, WireType::LengthDelimited) => title = reader.read_string()?,
            (9, WireType::LengthDelimited) => thumbnail_url = reader.read_string()?,
            _ => reader.skip(wire)?,
        }
    }
    Ok(RawBackupManga {
        source,
        url,
        title,
        thumbnail_url,
    })
}

fn maybe_gunzip(bytes: &[u8], max_out: usize) -> Result<Vec<u8>> {
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let decoder = GzDecoder::new(bytes);
        let mut out = Vec::new();
        decoder
            .take(max_out as u64 + 1)
            .read_to_end(&mut out)
            .context("decompress gzip protobuf payload")?;
        ensure!(
            out.len() <= max_out,
            "decompressed Mihon payload exceeds safety limit"
        );
        Ok(out)
    } else {
        ensure!(bytes.len() <= max_out, "Mihon payload exceeds safety limit");
        Ok(bytes.to_vec())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WireType {
    Varint,
    Fixed64,
    LengthDelimited,
    Fixed32,
}

struct ProtoReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> ProtoReader<'a> {
    fn new(bytes: &'a [u8], depth: usize) -> Self {
        Self {
            bytes,
            pos: 0,
            depth,
        }
    }

    fn next_field(&mut self) -> Result<Option<(u32, WireType)>> {
        ensure!(
            self.depth <= MAX_PROTO_DEPTH,
            "protobuf nesting depth exceeded"
        );
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = (tag >> 3) as u32;
        ensure!(field != 0, "invalid protobuf field 0");
        let wire = match tag & 0x07 {
            0 => WireType::Varint,
            1 => WireType::Fixed64,
            2 => WireType::LengthDelimited,
            5 => WireType::Fixed32,
            other => bail!("unsupported protobuf wire type {other}"),
        };
        Ok(Some((field, wire)))
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            ensure!(self.pos < self.bytes.len(), "truncated protobuf varint");
            let byte = self.bytes[self.pos];
            self.pos += 1;
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
            ensure!(shift < 64, "protobuf varint overflow");
        }
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .context("protobuf length overflow")?;
        ensure!(end <= self.bytes.len(), "truncated protobuf bytes");
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String> {
        let slice = self.read_bytes()?;
        String::from_utf8(slice.to_vec()).context("invalid UTF-8 in protobuf string")
    }

    fn skip(&mut self, wire: WireType) -> Result<()> {
        match wire {
            WireType::Varint => {
                self.read_varint()?;
            }
            WireType::Fixed64 => {
                let end = self.pos.checked_add(8).context("protobuf skip overflow")?;
                ensure!(end <= self.bytes.len(), "truncated fixed64");
                self.pos = end;
            }
            WireType::LengthDelimited => {
                self.read_bytes()?;
            }
            WireType::Fixed32 => {
                let end = self.pos.checked_add(4).context("protobuf skip overflow")?;
                ensure!(end <= self.bytes.len(), "truncated fixed32");
                self.pos = end;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn encode_bytes_field(field: u32, payload: &[u8], out: &mut Vec<u8>) {
        encode_varint(((field as u64) << 3) | 2, out);
        encode_varint(payload.len() as u64, out);
        out.extend_from_slice(payload);
    }

    fn encode_varint_field(field: u32, value: u64, out: &mut Vec<u8>) {
        encode_varint((field as u64) << 3, out);
        encode_varint(value, out);
    }

    #[test]
    fn parses_legacy_flat_index_and_detects_native_providers() {
        let mut src = Vec::new();
        encode_bytes_field(1, b"MangaDex", &mut src);
        encode_bytes_field(2, b"en", &mut src);
        encode_varint_field(3, 2499283573021220255, &mut src);
        encode_bytes_field(4, b"https://mangadex.org", &mut src);

        let mut ext = Vec::new();
        encode_bytes_field(1, b"MangaDex", &mut ext);
        encode_bytes_field(2, b"eu.kanade.tachiyomi.extension.all.mangadex", &mut ext);
        encode_bytes_field(3, b"tachiyomi-all.mangadex-v1.4.200.apk", &mut ext);
        encode_bytes_field(4, b"all", &mut ext);
        encode_varint_field(5, 200, &mut ext);
        encode_bytes_field(6, b"1.4.200", &mut ext);
        encode_varint_field(7, 0, &mut ext);
        encode_bytes_field(9, &src, &mut ext);

        let mut index = Vec::new();
        encode_bytes_field(1, &ext, &mut index);

        let parsed = parse_index_pb(&index).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "MangaDex");
        assert_eq!(parsed[0].native_provider, Some(Provider::MangaDex));
        assert_eq!(parsed[0].sources[0].base_url, "https://mangadex.org");
    }

    #[test]
    fn parses_gzipped_keiyoushi_v2_index() {
        let mut source = Vec::new();
        encode_varint_field(1, 2499283573021220255, &mut source);
        encode_bytes_field(2, b"MangaDex (French)", &mut source);
        encode_bytes_field(3, b"fr", &mut source);
        encode_bytes_field(4, b"https://mangadex.org", &mut source);

        let mut resources = Vec::new();
        encode_bytes_field(
            1,
            b"https://example.org/release/mangadex.apk",
            &mut resources,
        );
        encode_bytes_field(
            501,
            b"https://example.org/release/mangadex.jar",
            &mut resources,
        );

        let mut extension = Vec::new();
        encode_bytes_field(1, b"MangaDex", &mut extension);
        encode_bytes_field(
            2,
            b"eu.kanade.tachiyomi.extension.all.mangadex",
            &mut extension,
        );
        encode_bytes_field(3, &resources, &mut extension);
        encode_bytes_field(4, b"1.6", &mut extension);
        encode_varint_field(5, 200, &mut extension);
        encode_bytes_field(6, b"1.6.200", &mut extension);
        encode_varint_field(7, 1, &mut extension);
        encode_bytes_field(8, &source, &mut extension);

        let mut list = Vec::new();
        encode_bytes_field(1, &extension, &mut list);
        let mut index = Vec::new();
        encode_bytes_field(1, b"Keiyoushi", &mut index);
        encode_bytes_field(101, &list, &mut index);
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&index).unwrap();
        let extensions = parse_index_pb(&gzip.finish().unwrap()).unwrap();

        assert_eq!(extensions.len(), 1);
        let entry = &extensions[0];
        assert_eq!(entry.name, "MangaDex");
        assert_eq!(entry.apk, "mangadex.apk");
        assert_eq!(entry.lang, "all");
        assert_eq!(entry.code, 200);
        assert_eq!(entry.version, "1.6.200");
        assert!(!entry.nsfw);
        assert_eq!(entry.native_provider, Some(Provider::MangaDex));
        assert_eq!(entry.sources[0].id, 2499283573021220255);
        assert_eq!(entry.sources[0].lang, "fr");
        assert_eq!(entry.sources[0].base_url, "https://mangadex.org");
        assert!(entry.matches_query("french"));
    }

    #[test]
    fn imports_gzipped_tachibk_and_filters_unsupported_sources() {
        let mut src_supported = Vec::new();
        encode_bytes_field(1, b"MangaDex", &mut src_supported);
        encode_varint_field(2, 1001, &mut src_supported);

        let mut src_unknown = Vec::new();
        encode_bytes_field(1, b"SomeUnsupportedSite", &mut src_unknown);
        encode_varint_field(2, 2002, &mut src_unknown);

        let mut manga_supported = Vec::new();
        encode_varint_field(1, 1001, &mut manga_supported);
        encode_bytes_field(
            2,
            b"/manga/32d76d19-8a05-4db0-9fc2-e0b0648fe9d0",
            &mut manga_supported,
        );
        encode_bytes_field(3, b"Solo Leveling", &mut manga_supported);

        let mut manga_unsupported = Vec::new();
        encode_varint_field(1, 2002, &mut manga_unsupported);
        encode_bytes_field(2, b"/manga/unknown", &mut manga_unsupported);
        encode_bytes_field(3, b"Unknown Series", &mut manga_unsupported);

        let mut backup = Vec::new();
        encode_bytes_field(1, &manga_supported, &mut backup);
        encode_bytes_field(1, &manga_unsupported, &mut backup);
        encode_bytes_field(101, &src_supported, &mut backup);
        encode_bytes_field(101, &src_unknown, &mut backup);

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&backup).unwrap();
        let compressed = gz.finish().unwrap();

        let report = parse_tachibk_backup(&compressed).unwrap();
        assert_eq!(report.bookmarks.len(), 1);
        assert_eq!(report.bookmarks[0].provider, Provider::MangaDex);
        assert_eq!(
            report.bookmarks[0].url,
            "https://mangadex.org/title/32d76d19-8a05-4db0-9fc2-e0b0648fe9d0"
        );
        assert_eq!(report.unsupported, 1);
        assert_eq!(
            report.unsupported_sources.get("SomeUnsupportedSite"),
            Some(&1)
        );
    }

    #[test]
    fn validate_repo_url_blocks_ssrf_and_allows_github() {
        assert!(validate_repo_url(&Url::parse(KEIYOUSHI_INDEX_PB_URL).unwrap()).is_ok());
        assert!(validate_repo_url(
            &Url::parse("https://raw.githubusercontent.com/keiyoushi/extensions/repo/index.pb")
                .unwrap()
        )
        .is_ok());
        assert!(validate_repo_url(
            &Url::parse("http://github.com/keiyoushi/extensions/raw/repo/index.pb").unwrap()
        )
        .is_err());
        assert!(validate_repo_url(&Url::parse("https://127.0.0.1/index.pb").unwrap()).is_err());
        assert!(validate_repo_url(&Url::parse("https://169.254.169.254/latest").unwrap()).is_err());
        assert!(validate_repo_url(&Url::parse("https://10.0.0.1/index.pb").unwrap()).is_err());
        assert!(validate_repo_url(&Url::parse("https://[::1]/index.pb").unwrap()).is_err());
        assert!(validate_repo_url(&Url::parse("https://evil.example/index.pb").unwrap()).is_err());
        assert!(
            validate_repo_url(&Url::parse("https://user@github.com/repo/index.pb").unwrap())
                .is_err()
        );
    }

    #[test]
    fn proto_parsers_reject_excessive_item_counts_and_sizes() {
        let mut oversized_index = Vec::new();
        for _ in 0..=MAX_REPO_EXTENSIONS {
            encode_bytes_field(1, &[], &mut oversized_index);
        }
        assert!(parse_index_pb(&oversized_index).is_err());

        let mut oversized_backup = Vec::new();
        for _ in 0..=MAX_BACKUP_MANGA {
            encode_bytes_field(1, &[], &mut oversized_backup);
        }
        assert!(parse_tachibk_backup(&oversized_backup).is_err());

        let too_large = vec![0u8; MAX_REPO_BYTES + 1];
        assert!(parse_index_pb(&too_large).is_err());
    }

    #[test]
    fn imports_mangadot_relative_url_from_tachibk() {
        let mut src = Vec::new();
        encode_bytes_field(1, b"MangaDot", &mut src);
        encode_varint_field(2, 3003, &mut src);

        let mut manga = Vec::new();
        encode_varint_field(1, 3003, &mut manga);
        encode_bytes_field(2, b"/manga/115", &mut manga);
        encode_bytes_field(3, b"Sample MangaDot Series", &mut manga);

        let mut backup = Vec::new();
        encode_bytes_field(1, &manga, &mut backup);
        encode_bytes_field(101, &src, &mut backup);

        let report = parse_tachibk_backup(&backup).unwrap();
        assert_eq!(report.bookmarks.len(), 1);
        assert_eq!(report.bookmarks[0].provider, Provider::MangaDot);
        assert_eq!(report.bookmarks[0].url, "https://mangadot.net/manga/115");
    }
}
