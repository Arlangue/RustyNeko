//! Series-level `ComicInfo.xml` generation from AniList metadata.
//!
//! Kavita reads `ComicInfo.xml` from the root of a CBZ archive. This module
//! writes the same document into a manga folder so it can be embedded into the
//! chapters or consumed by other library tools.

use crate::anilist::{AniListDate, AniListMedia};
use std::{
    fs::File,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

pub const FILE_NAME: &str = "ComicInfo.xml";

/// Build a complete `ComicInfo.xml` document from AniList metadata.
pub fn from_anilist(media: &AniListMedia) -> String {
    let title = media.display_title();
    let native = media
        .title
        .native
        .as_deref()
        .map(str::trim)
        .filter(|native| !native.is_empty() && !native.eq_ignore_ascii_case(&title));

    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ComicInfo>\n");
    push(&mut out, "Series", &title);
    push(&mut out, "Title", &title);
    push(&mut out, "Manga", "YesAndRightToLeft");
    if let Some(native) = native {
        push(&mut out, "LocalizedSeries", native);
    }
    push(
        &mut out,
        "Summary",
        &clean_description(media.description.as_deref().unwrap_or("")),
    );
    if let Some(date) = media.start_date.non_empty() {
        if let Some(year) = date.year {
            push(&mut out, "Year", &year.to_string());
        }
        if let Some(month) = date.month {
            push(&mut out, "Month", &month.to_string());
        }
        if let Some(day) = date.day {
            push(&mut out, "Day", &day.to_string());
        }
    }
    push(&mut out, "Genre", &join_unique(&media.genres));
    push(&mut out, "Tags", &collect_tags(media));
    push(&mut out, "Web", media.site_url.as_deref().unwrap_or(""));

    if media.status.as_deref() == Some("FINISHED") {
        if let Some(chapters) = media.chapters.filter(|&chapters| chapters > 0) {
            push(&mut out, "Count", &chapters.to_string());
        }
    }
    if media.is_adult {
        push(&mut out, "AgeRating", "M");
    }

    let staff = StaffCredits::from_media(media);
    push(&mut out, "Writer", &staff.writers.join(", "));
    push(&mut out, "Penciller", &staff.pencillers.join(", "));
    push(&mut out, "Inker", &staff.inkers.join(", "));
    push(&mut out, "Colorist", &staff.colorists.join(", "));
    push(&mut out, "Letterer", &staff.letterers.join(", "));
    push(&mut out, "CoverArtist", &staff.cover_artists.join(", "));
    push(&mut out, "Editor", &staff.editors.join(", "));
    push(&mut out, "Translator", &staff.translators.join(", "));
    push(&mut out, "Characters", &main_characters(media));
    push(&mut out, "Notes", &anilist_notes(media, &title));

    out.push_str("</ComicInfo>\n");
    out
}

/// Write `ComicInfo.xml` atomically into a manga folder.
pub fn write_to_directory(directory: &Path, xml: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(directory).map_err(|error| {
        format!(
            "Impossible de crÃ©er le dossier {} : {error}",
            directory.display()
        )
    })?;
    let destination = directory.join(FILE_NAME);
    let mut temporary = tempfile::NamedTempFile::new_in(directory).map_err(|error| {
        format!(
            "Impossible de prÃ©parer lâ€™Ã©criture de {} : {error}",
            destination.display()
        )
    })?;
    temporary
        .write_all(xml.as_bytes())
        .map_err(|error| format!("Impossible dâ€™Ã©crire {} : {error}", destination.display()))?;
    temporary.persist(&destination).map_err(|error| {
        format!(
            "Impossible de publier {} : {}",
            destination.display(),
            error.error
        )
    })?;
    Ok(destination)
}

/// CBZ archives stored directly inside a manga folder.
pub fn cbz_archives(directory: &Path) -> Vec<PathBuf> {
    let mut archives = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("cbz"))
        })
        .collect::<Vec<_>>();
    archives.sort();
    archives
}

/// Insert or replace the root `ComicInfo.xml` inside a CBZ archive.
///
/// The archive is rebuilt beside the original and published atomically, so a
/// failure leaves the existing file untouched. Returns `Ok(false)` when the
/// archive already contains exactly the requested metadata.
pub fn embed_in_cbz(path: &Path, xml: &str) -> Result<bool, String> {
    let source = File::open(path)
        .map_err(|error| format!("Impossible d’ouvrir {} : {error}", path.display()))?;
    let mut archive = ZipArchive::new(source)
        .map_err(|error| format!("Archive CBZ invalide {} : {error}", path.display()))?;

    if let Ok(mut existing) = archive.by_name(FILE_NAME) {
        let mut current = Vec::new();
        existing
            .read_to_end(&mut current)
            .map_err(|error| format!("Lecture de {} impossible : {error}", path.display()))?;
        if current == xml.as_bytes() {
            return Ok(false);
        }
    }

    let parent = path
        .parent()
        .ok_or_else(|| format!("Dossier introuvable pour {}", path.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
        format!(
            "Impossible de préparer la réécriture de {} : {error}",
            path.display()
        )
    })?;

    {
        let mut writer = ZipWriter::new(temporary.as_file_mut());
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(|error| {
                format!("Entrée ZIP illisible dans {} : {error}", path.display())
            })?;
            let name = entry.name().to_owned();
            if name.eq_ignore_ascii_case(FILE_NAME) {
                continue;
            }
            let permissions = entry.unix_mode().unwrap_or(0o644);
            if entry.is_dir() {
                let options = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(permissions);
                writer
                    .add_directory(name, options)
                    .map_err(|error| format!("Écriture ZIP impossible : {error}"))?;
                continue;
            }
            let options = SimpleFileOptions::default()
                .compression_method(entry.compression())
                .unix_permissions(permissions);
            writer
                .start_file(name, options)
                .map_err(|error| format!("Écriture ZIP impossible : {error}"))?;
            std::io::copy(&mut entry, &mut writer)
                .map_err(|error| format!("Copie d’une page impossible : {error}"))?;
        }
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .unix_permissions(0o644);
        writer
            .start_file(FILE_NAME, options)
            .map_err(|error| format!("Écriture ZIP impossible : {error}"))?;
        writer
            .write_all(xml.as_bytes())
            .map_err(|error| format!("Écriture de ComicInfo.xml impossible : {error}"))?;
        writer
            .finish()
            .map_err(|error| format!("Finalisation de {} impossible : {error}", path.display()))?;
    }

    temporary
        .as_file()
        .sync_all()
        .map_err(|error| format!("Synchronisation de {} impossible : {error}", path.display()))?;
    // Windows refuses to replace a file that is still open, and `archive`
    // owns the source handle.
    drop(archive);
    temporary.persist(path).map_err(|error| {
        format!(
            "Impossible de remplacer {} : {}",
            path.display(),
            error.error
        )
    })?;
    Ok(true)
}

fn push(out: &mut String, name: &str, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    out.push_str("  <");
    out.push_str(name);
    out.push('>');
    out.push_str(&escape(value));
    out.push_str("</");
    out.push_str(name);
    out.push_str(">\n");
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn join_unique(values: &[String]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for value in values {
        let value = value.trim();
        if !value.is_empty()
            && !out
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(value))
        {
            out.push(value);
        }
    }
    out.join(", ")
}

fn collect_tags(media: &AniListMedia) -> String {
    let mut tags = media
        .tags
        .iter()
        .filter(|tag| !tag.is_media_spoiler && tag.rank.unwrap_or(0) >= 10)
        .filter_map(|tag| {
            tag.name
                .as_deref()
                .map(|name| (tag.rank.unwrap_or(0), name.trim()))
        })
        .filter(|(_, name)| !name.is_empty())
        .collect::<Vec<_>>();
    tags.sort_by_key(|tag| std::cmp::Reverse(tag.0));
    tags.truncate(30);
    join_unique(
        &tags
            .into_iter()
            .map(|(_, name)| name.to_owned())
            .collect::<Vec<_>>(),
    )
}

fn main_characters(media: &AniListMedia) -> String {
    let mut characters = Vec::new();
    for edge in &media.characters.edges {
        if edge.role.as_deref() != Some("MAIN") {
            continue;
        }
        let Some(name) = edge
            .node
            .as_ref()
            .and_then(|node| node.name.full.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        characters.push(name.to_owned());
    }
    characters.truncate(15);
    join_unique(&characters)
}

#[derive(Default)]
struct StaffCredits {
    writers: Vec<String>,
    pencillers: Vec<String>,
    inkers: Vec<String>,
    colorists: Vec<String>,
    letterers: Vec<String>,
    cover_artists: Vec<String>,
    editors: Vec<String>,
    translators: Vec<String>,
}

impl StaffCredits {
    fn from_media(media: &AniListMedia) -> Self {
        let mut credits = Self::default();
        for edge in &media.staff.edges {
            let Some(name) = edge
                .node
                .as_ref()
                .and_then(|node| node.name.full.as_deref())
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let role = edge.role.as_deref().unwrap_or("").to_ascii_lowercase();
            if role.contains("story") || role.contains("original") {
                credits.writers.push(name.to_owned());
            }
            if role.contains("art") || role.contains("illustr") {
                credits.pencillers.push(name.to_owned());
            }
            if role.contains("ink") {
                credits.inkers.push(name.to_owned());
            }
            if role.contains("color") {
                credits.colorists.push(name.to_owned());
            }
            if role.contains("letter") {
                credits.letterers.push(name.to_owned());
            }
            if role.contains("cover") {
                credits.cover_artists.push(name.to_owned());
            }
            if role.contains("edit") {
                credits.editors.push(name.to_owned());
            }
            if role.contains("translat") {
                credits.translators.push(name.to_owned());
            }
        }
        if credits.cover_artists.is_empty() {
            credits.cover_artists = credits.pencillers.clone();
        }
        credits.deduplicate();
        credits
    }

    fn deduplicate(&mut self) {
        for list in [
            &mut self.writers,
            &mut self.pencillers,
            &mut self.inkers,
            &mut self.colorists,
            &mut self.letterers,
            &mut self.cover_artists,
            &mut self.editors,
            &mut self.translators,
        ] {
            list.sort_by_key(|name| name.to_lowercase());
            list.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
        }
    }
}

fn anilist_notes(media: &AniListMedia, title: &str) -> String {
    let mut lines = Vec::new();
    if let Some(site_url) = media.site_url.as_deref().filter(|url| !url.is_empty()) {
        lines.push(format!("AniList: {site_url}"));
    } else if media.id != 0 {
        lines.push(format!("AniList: https://anilist.co/manga/{}", media.id));
    }
    if let Some(id_mal) = media.id_mal {
        lines.push(format!("MyAnimeList ID: {id_mal}"));
    }

    let alternative_titles = media
        .title_candidates()
        .filter(|candidate| !candidate.eq_ignore_ascii_case(title))
        .collect::<Vec<_>>();
    if !alternative_titles.is_empty() {
        lines.push(format!(
            "Alternative titles: {}",
            alternative_titles.join(" | ")
        ));
    }
    if let Some(status) = media.status.as_deref() {
        lines.push(format!("Status: {}", humanize(status)));
    }
    if let Some(format) = media.format.as_deref() {
        lines.push(format!("Format: {}", humanize(format)));
    }
    if let Some(source) = media.source.as_deref() {
        lines.push(format!("Source: {}", humanize(source)));
    }
    if let Some(country) = media.country_of_origin.as_deref() {
        lines.push(format!("Country of origin: {country}"));
    }
    if let Some(chapters) = media.chapters {
        lines.push(format!("Chapters: {chapters}"));
    }
    if let Some(volumes) = media.volumes {
        lines.push(format!("Volumes: {volumes}"));
    }
    if let Some(score) = media.average_score.or(media.mean_score) {
        lines.push(format!("Score: {score}/100"));
    }
    if let Some(popularity) = media.popularity {
        lines.push(format!("Popularity: {popularity}"));
    }
    if let Some(favourites) = media.favourites {
        lines.push(format!("Favourites: {favourites}"));
    }
    if let Some(start) = media.start_date.non_empty().map(format_date) {
        lines.push(format!("Start date: {start}"));
    }
    if let Some(end) = media.end_date.non_empty().map(format_date) {
        lines.push(format!("End date: {end}"));
    }

    let relations = media
        .relations
        .edges
        .iter()
        .filter_map(|edge| {
            let node = edge.node.as_ref()?;
            let title = node
                .title
                .english
                .as_deref()
                .or(node.title.romaji.as_deref())?;
            let relation = edge
                .relation_type
                .as_deref()
                .map(humanize)
                .unwrap_or_else(|| "Related".to_owned());
            Some(format!("{title} ({relation})"))
        })
        .collect::<Vec<_>>();
    if !relations.is_empty() {
        lines.push(format!("Relations: {}", relations.join("; ")));
    }

    let links = media
        .external_links
        .iter()
        .filter_map(|link| match (link.site.as_deref(), link.url.as_deref()) {
            (Some(site), Some(url)) if !url.is_empty() => Some(format!("{site} ({url})")),
            (None, Some(url)) if !url.is_empty() => Some(url.to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !links.is_empty() {
        lines.push(format!("Links: {}", links.join("; ")));
    }

    lines.join("\n")
}

fn format_date(date: &AniListDate) -> String {
    match (date.year, date.month, date.day) {
        (Some(year), Some(month), Some(day)) => format!("{year:04}-{month:02}-{day:02}"),
        (Some(year), Some(month), None) => format!("{year:04}-{month:02}"),
        (Some(year), None, _) => format!("{year:04}"),
        _ => String::new(),
    }
}

fn humanize(value: &str) -> String {
    value
        .split('_')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut characters = word.chars();
            match characters.next() {
                Some(first) => {
                    let rest = characters.as_str().to_lowercase();
                    format!("{first}{rest}")
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn clean_description(raw: &str) -> String {
    let mut without_breaks = raw
        .replace("<br />", "\n")
        .replace("<br/>", "\n")
        .replace("<br>", "\n");
    if without_breaks.contains("<br >") {
        without_breaks = without_breaks.replace("<br >", "\n");
    }

    let mut plain = String::with_capacity(without_breaks.len());
    let mut inside_tag = false;
    for character in without_breaks.chars() {
        match character {
            '<' => inside_tag = true,
            '>' if inside_tag => inside_tag = false,
            _ if !inside_tag => plain.push(character),
            _ => {}
        }
    }

    let decoded = decode_entities(&plain);
    let mut lines = decoded
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty())
        .collect::<Vec<_>>();
    while lines.last() == Some(&"") {
        lines.pop();
    }
    let mut cleaned = String::new();
    let mut previous_blank = false;
    for line in lines {
        let blank = line.is_empty();
        if blank && previous_blank {
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push('\n');
        }
        cleaned.push_str(line);
        previous_blank = blank;
    }
    cleaned
}

fn decode_entities(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&mdash;", "â€”")
        .replace("&ndash;", "â€“")
        .replace("&hellip;", "â€¦")
        .replace("&nbsp;", " ")
        .replace("&rsquo;", "â€™")
        .replace("&lsquo;", "â€˜")
        .replace("&ldquo;", "â€œ")
        .replace("&rdquo;", "â€")
        .replace("&amp;", "&")
}

impl AniListDate {
    fn non_empty(&self) -> Option<&Self> {
        self.year.is_some().then_some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(json: &str) -> AniListMedia {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn builds_kavita_friendly_comic_info_from_anilist() {
        let media = media(
            r##"{
                "id": 30013,
                "idMal": 13,
                "siteUrl": "https://anilist.co/manga/30013",
                "title": { "romaji": "Shingeki no Kyojin", "english": "Attack on Titan", "native": "é€²æ’ƒã®å·¨äºº", "userPreferred": "Attack on Titan" },
                "synonyms": ["AoT"],
                "description": "<i>Humans</i> vs &quot;Titans&quot;.<br>Second line &amp; more.",
                "format": "MANGA",
                "status": "FINISHED",
                "source": "ORIGINAL",
                "countryOfOrigin": "JP",
                "startDate": { "year": 2009, "month": 9, "day": 9 },
                "endDate": { "year": 2021, "month": 4, "day": 9 },
                "chapters": 139,
                "volumes": 34,
                "averageScore": 84,
                "popularity": 500000,
                "favourites": 20000,
                "isAdult": false,
                "genres": ["Action", "Drama"],
                "tags": [
                    { "name": "Military", "rank": 90, "isMediaSpoiler": false },
                    { "name": "Spoiler", "rank": 99, "isMediaSpoiler": true }
                ],
                "coverImage": { "extraLarge": "https://s4.anilist.co/file/anilistcdn/media/manga/cover/x.jpg", "large": null, "color": "#123456" },
                "staff": { "edges": [
                    { "role": "Story & Art", "node": { "name": { "full": "Hajime Isayama" } } },
                    { "role": "Editor", "node": { "name": { "full": "Editor Name" } } }
                ] },
                "characters": { "edges": [
                    { "role": "MAIN", "node": { "name": { "full": "Eren Yeager" } } },
                    { "role": "SUPPORTING", "node": { "name": { "full": "Someone Else" } } }
                ] },
                "relations": { "edges": [
                    { "relationType": "ADAPTATION", "node": { "id": 1, "title": { "romaji": "Shingeki no Kyojin", "english": "Attack on Titan" }, "type": "ANIME" } }
                ] },
                "externalLinks": [ { "site": "Official Site", "url": "https://example.com" } ]
            }"##,
        );

        let xml = from_anilist(&media);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
        assert!(xml.contains("<Series>Attack on Titan</Series>"));
        assert!(xml.contains("<LocalizedSeries>é€²æ’ƒã®å·¨äºº</LocalizedSeries>"));
        assert!(xml
            .contains("<Summary>Humans vs &quot;Titans&quot;.\nSecond line &amp; more.</Summary>"));
        assert!(xml.contains("<Year>2009</Year>"));
        assert!(xml.contains("<Month>9</Month>"));
        assert!(xml.contains("<Count>139</Count>"));
        assert!(xml.contains("<Writer>Hajime Isayama</Writer>"));
        assert!(xml.contains("<Penciller>Hajime Isayama</Penciller>"));
        assert!(xml.contains("<CoverArtist>Hajime Isayama</CoverArtist>"));
        assert!(xml.contains("<Editor>Editor Name</Editor>"));
        assert!(xml.contains("<Characters>Eren Yeager</Characters>"));
        assert!(xml.contains("<Tags>Military</Tags>"));
        assert!(!xml.contains("Spoiler</"));
        assert!(xml.contains("MyAnimeList ID: 13"));
        assert!(xml.contains("Attack on Titan (Adaptation)"));
        assert!(xml.contains("Official Site (https://example.com)"));
        assert!(xml.ends_with("</ComicInfo>\n"));
    }

    #[test]
    fn omits_count_while_series_is_releasing_and_handles_empty_metadata() {
        let media = media(
            r##"{
                "id": 1,
                "title": { "romaji": "Ongoing" },
                "status": "RELEASING",
                "chapters": 50,
                "isAdult": false,
                "genres": [],
                "tags": [],
                "staff": { "edges": [] },
                "characters": { "edges": [] },
                "relations": { "edges": [] },
                "externalLinks": []
            }"##,
        );
        let xml = from_anilist(&media);
        assert!(xml.contains("<Series>Ongoing</Series>"));
        assert!(!xml.contains("<Count>"));
        assert!(!xml.contains("<Summary>"));
        assert!(!xml.contains("<Year>"));
    }

    #[test]
    fn description_tags_and_entities_are_normalized() {
        assert_eq!(
            clean_description("  <b>Hello</b> &amp; <i>world</i>.<br />Next  "),
            "Hello & world.\nNext"
        );
    }

    #[test]
    fn writes_and_replaces_the_series_sidecar_file() {
        let directory = tempfile::tempdir().unwrap();
        let first = write_to_directory(directory.path(), "<ComicInfo/>").unwrap();
        assert_eq!(first.file_name().unwrap(), FILE_NAME);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "<ComicInfo/>");

        let second = write_to_directory(
            directory.path(),
            "<ComicInfo><Series>X</Series></ComicInfo>",
        )
        .unwrap();
        assert!(std::fs::read_to_string(second)
            .unwrap()
            .contains("<Series>X</Series>"));
    }

    #[test]
    fn embeds_comic_info_in_existing_cbz_without_touching_pages() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("Chapter 1.cbz");
        {
            let file = File::create(&path).unwrap();
            let mut archive = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            archive.start_file("001.jpg", options).unwrap();
            archive.write_all(b"page one").unwrap();
            archive.start_file(FILE_NAME, options).unwrap();
            archive
                .write_all(b"<ComicInfo><Series>Old</Series></ComicInfo>")
                .unwrap();
            archive.finish().unwrap();
        }

        let xml = "<ComicInfo><Series>New</Series></ComicInfo>";
        assert!(embed_in_cbz(&path, xml).unwrap());
        assert!(!embed_in_cbz(&path, xml).unwrap());

        let mut archive = ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let mut page = Vec::new();
        archive
            .by_name("001.jpg")
            .unwrap()
            .read_to_end(&mut page)
            .unwrap();
        assert_eq!(page, b"page one");

        let mut metadata = String::new();
        archive
            .by_name(FILE_NAME)
            .unwrap()
            .read_to_string(&mut metadata)
            .unwrap();
        assert_eq!(metadata, xml);
    }

    #[test]
    fn lists_only_cbz_archives_from_a_series_folder() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("Chapter 1.cbz"), b"x").unwrap();
        std::fs::write(directory.path().join("Chapter 2.CBZ"), b"x").unwrap();
        std::fs::write(directory.path().join("ComicInfo.xml"), b"x").unwrap();
        std::fs::create_dir(directory.path().join("Chapter 3")).unwrap();

        let archives = cbz_archives(directory.path());
        assert_eq!(archives.len(), 2);
        assert!(archives.iter().all(|path| path
            .extension()
            .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("cbz"))));
    }
}
