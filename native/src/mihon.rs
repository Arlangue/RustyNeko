//! Pure-Rust Mihon / Tachiyomi compatibility:
//! - Imports `.tachibk` / `.proto.gz` library backups into native RustyNeko
//!   bookmarks for supported manga providers.

use crate::provider::Provider;
use anyhow::{bail, ensure, Context, Result};
use flate2::read::GzDecoder;
use reqwest::Url;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
};

const MAX_BACKUP_COMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const MAX_BACKUP_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
const MAX_BACKUP_MANGA: usize = 50_000;
const MAX_BACKUP_SOURCES: usize = 10_000;
const MAX_PROTO_DEPTH: usize = 16;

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

fn detect_native_provider(source_name: &str) -> Option<Provider> {
    let normalized = source_name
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

    let provider = source_name.and_then(detect_native_provider)?;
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
    fn proto_parsers_reject_excessive_item_counts_and_sizes() {
        let mut oversized_backup = Vec::new();
        for _ in 0..=MAX_BACKUP_MANGA {
            encode_bytes_field(1, &[], &mut oversized_backup);
        }
        assert!(parse_tachibk_backup(&oversized_backup).is_err());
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
