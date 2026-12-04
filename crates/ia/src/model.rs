//! Internet Archive metadata documents, file selection and item mapping.

use serde::Deserialize;
use serde_json::Value;

use crate::canonical;

/// `GET /metadata/{identifier}` response, reduced to the fields we use.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct IaMetadata {
    #[serde(default)]
    pub files: Vec<IaFile>,
    #[serde(default)]
    pub metadata: Option<IaItemMetadata>,
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub item_last_updated: Option<i64>,
    #[serde(default)]
    pub is_dark: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IaFile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default, deserialize_with = "de_u64_opt")]
    pub size: Option<u64>,
    #[serde(default)]
    pub md5: Option<String>,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub crc32: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default, deserialize_with = "de_bool_opt")]
    pub private: Option<bool>,
}

impl IaFile {
    pub fn is_directory(&self) -> bool {
        self.name.ends_with('/')
    }

    pub fn is_hidden_metadata(&self) -> bool {
        self.name
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with('_'))
    }

    /// Best available upstream checksum, used as the dedupe key.
    pub fn dedupe_checksum(&self) -> String {
        if let Some(sha1) = self
            .sha1
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            return format!("sha1:{}", sha1.trim().to_ascii_lowercase());
        }
        if let Some(md5) = self.md5.as_deref().filter(|value| !value.trim().is_empty()) {
            return format!("md5:{}", md5.trim().to_ascii_lowercase());
        }
        if let Some(crc32) = self
            .crc32
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            return format!("crc32:{}", crc32.trim().to_ascii_lowercase());
        }
        format!("size:{}", self.size.unwrap_or(0))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IaItemMetadata {
    #[serde(default)]
    pub identifier: Option<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub title: Vec<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub description: Vec<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub creator: Vec<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub date: Vec<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub year: Vec<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub subject: Vec<String>,
    #[serde(default)]
    pub licenseurl: Option<String>,
    #[serde(default)]
    pub mediatype: Option<String>,
    #[serde(default, deserialize_with = "de_string_or_seq")]
    pub collection: Vec<String>,
}

/// One selected file plus the download URL.
#[derive(Debug, Clone)]
pub struct SelectedFile {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub md5: Option<String>,
    pub sha1: Option<String>,
    pub crc32: Option<String>,
}

/// Result of a metadata-only dry run.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IaPlan {
    pub identifier: String,
    pub title: String,
    pub description: String,
    pub files: Vec<PlannedFile>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub skipped: usize,
    pub mediatype: Option<String>,
    pub collections: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlannedFile {
    pub name: String,
    pub size: u64,
    pub checksum: String,
    pub url: String,
}

/// Selection rules from the CLI/UI. Globs support `*` and `?`.
#[derive(Debug, Clone, Default)]
pub struct FileFilter {
    pub globs: Vec<String>,
}

impl FileFilter {
    pub fn from_args(patterns: &[String]) -> Self {
        let mut globs = Vec::new();
        for pattern in patterns {
            for part in pattern.split(',') {
                let part = part.trim();
                if !part.is_empty() {
                    globs.push(part.to_string());
                }
            }
        }
        Self { globs }
    }

    pub fn matches(&self, file: &IaFile) -> bool {
        if file.is_directory() || file.private.unwrap_or(false) {
            return false;
        }
        if self.globs.is_empty() {
            return !file.is_hidden_metadata();
        }
        self.globs.iter().any(|glob| glob_match(glob, &file.name))
    }
}

/// Build the dry-run plan from parsed metadata and a filter.
pub fn plan(identifier: &str, metadata: &IaMetadata, filter: &FileFilter) -> IaPlan {
    let item = metadata.metadata.clone().unwrap_or_default();
    let mut files = Vec::new();
    let mut skipped = 0usize;
    let mut total_bytes = 0u64;
    for file in &metadata.files {
        if filter.matches(file) {
            let size = file.size.unwrap_or(0);
            total_bytes = total_bytes.saturating_add(size);
            files.push(PlannedFile {
                name: file.name.clone(),
                size,
                checksum: file.dedupe_checksum(),
                url: download_url(identifier, &file.name),
            });
        } else {
            skipped += 1;
        }
    }
    IaPlan {
        identifier: identifier.to_string(),
        title: item
            .title
            .first()
            .cloned()
            .unwrap_or_else(|| identifier.to_string()),
        description: item.description.join("\n"),
        file_count: files.len(),
        files,
        total_bytes,
        skipped,
        mediatype: item.mediatype.clone(),
        collections: item.collection.clone(),
    }
}

pub fn download_url(identifier: &str, filename: &str) -> String {
    let encoded: Vec<String> = filename
        .split('/')
        .map(|part| url::form_urlencoded::byte_serialize(part.as_bytes()).collect())
        .collect();
    format!(
        "https://archive.org/download/{}/{}",
        url::form_urlencoded::byte_serialize(identifier.as_bytes()).collect::<String>(),
        encoded.join("/")
    )
}

/// Metadata mapped onto the archive item model.
#[derive(Debug, Clone, Default)]
pub struct ItemMapping {
    pub title: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub year: Option<String>,
}

pub fn map_item(metadata: &IaMetadata, identifier: &str, filename: &str) -> ItemMapping {
    let item = metadata.metadata.clone().unwrap_or_default();
    let title = match item.title.first() {
        Some(title) if !title.trim().is_empty() => format!("{title} — {filename}"),
        _ => format!("{identifier} — {filename}"),
    };
    let description = if item.description.is_empty() {
        None
    } else {
        Some(item.description.join("\n"))
    };

    let year = item
        .date
        .first()
        .and_then(|date| date.get(0..4))
        .or_else(|| item.year.first().map(String::as_str))
        .filter(|year| year.len() == 4 && year.chars().all(|c| c.is_ascii_digit()))
        .map(str::to_string);

    let mut tags = vec!["source:ia".to_string()];
    if let Some(year) = &year {
        tags.push(format!("year:{year}"));
    }
    if let Some(license) = license_tag(item.licenseurl.as_deref()) {
        tags.push(license);
    }
    for creator in item.creator.iter().take(4) {
        if let Some(tag) = safe_tag("creator", creator) {
            tags.push(tag);
        }
    }
    for subject in item.subject.iter().take(8) {
        for part in subject.split([';', ',']) {
            if let Some(tag) = safe_tag("subject", part) {
                tags.push(tag);
            }
        }
    }
    for collection in item.collection.iter().take(4) {
        if let Some(tag) = safe_tag("ia_collection", collection) {
            tags.push(tag);
        }
    }
    tags.sort();
    tags.dedup();

    ItemMapping {
        title,
        description,
        tags,
        year,
    }
}

fn license_tag(licenseurl: Option<&str>) -> Option<String> {
    let license = licenseurl?.trim();
    if license.is_empty() {
        return None;
    }
    let slug = license
        .trim_end_matches('/')
        .strip_prefix("https://creativecommons.org/licenses/")
        .or_else(|| license.strip_prefix("http://creativecommons.org/licenses/"))
        .unwrap_or(license)
        .replace(['/', ' '], "-");
    safe_tag("license", &slug)
}

fn safe_tag(namespace: &str, value: &str) -> Option<String> {
    let value: String = value
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(96)
        .collect();
    if value.is_empty() {
        return None;
    }
    let tag = format!("{namespace}:{value}");
    localwayback_core::repos::tags::valid_tag(&tag).then_some(tag)
}

/// Small glob matcher: `*` matches any run, `?` one character, case-insensitive.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let text = text.to_ascii_lowercase();
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Extract the year for timeline grouping from an IA date or timestamp.
pub fn year_of(timestamp_14: &str) -> String {
    timestamp_14.get(0..4).unwrap_or("unknown").to_string()
}

/// A timestamp we can display, derived from a CDX or WARC timestamp.
pub fn display_timestamp(timestamp_14: &str) -> String {
    if timestamp_14.len() >= 14 {
        format!(
            "{}-{}-{} {}:{}:{}",
            &timestamp_14[0..4],
            &timestamp_14[4..6],
            &timestamp_14[6..8],
            &timestamp_14[8..10],
            &timestamp_14[10..12],
            &timestamp_14[12..14]
        )
    } else {
        timestamp_14.to_string()
    }
}

pub fn url_key_of(url: &str) -> Option<String> {
    canonical::url_key(url)
}

fn de_string_or_seq<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::String(text) => vec![text],
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Value::Number(number) => vec![number.to_string()],
        Value::Null => Vec::new(),
        _ => Vec::new(),
    })
}

fn de_u64_opt<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    })
}

fn de_bool_opt<'de, D>(deserializer: D) -> std::result::Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Bool(value) => Some(value),
        Value::String(text) => Some(matches!(text.as_str(), "true" | "1" | "yes")),
        Value::Number(number) => Some(number.as_i64().unwrap_or(0) != 0),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> IaMetadata {
        serde_json::from_value(serde_json::json!({
            "server": "ia800",
            "dir": "/1/items/demo",
            "files": [
                {"name": "a.txt", "size": "5", "md5": "aa", "sha1": "bb", "crc32": "CC"},
                {"name": "dir/", "size": "0"},
                {"name": "_meta.xml", "size": "9"},
                {"name": "b.pdf", "size": 7, "sha1": "dd"},
                {"name": "private.txt", "private": "true", "size": "1"}
            ],
            "metadata": {
                "identifier": "demo",
                "title": "Demo item",
                "description": ["first", "second"],
                "creator": "Someone",
                "date": "1997-05-08",
                "subject": "zines; bbs",
                "licenseurl": "https://creativecommons.org/licenses/by/4.0/",
                "mediatype": "texts",
                "collection": ["opensource"]
            }
        }))
        .expect("metadata")
    }

    #[test]
    fn plans_default_files_and_skips_metadata() {
        let plan = plan("demo", &metadata(), &FileFilter::default());
        let names: Vec<&str> = plan.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["a.txt", "b.pdf"]);
        assert_eq!(plan.total_bytes, 12);
        assert_eq!(plan.skipped, 3);
    }

    #[test]
    fn glob_filters_and_dedupe_checksum() {
        let filter = FileFilter::from_args(&["*.pdf".to_string()]);
        let plan = plan("demo", &metadata(), &filter);
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].checksum, "sha1:dd");
    }

    #[test]
    fn maps_metadata_to_item_fields() {
        let mapping = map_item(&metadata(), "demo", "a.txt");
        assert_eq!(mapping.title, "Demo item — a.txt");
        assert_eq!(mapping.description.as_deref(), Some("first\nsecond"));
        assert!(mapping.tags.contains(&"source:ia".to_string()));
        assert!(mapping.tags.contains(&"year:1997".to_string()));
        assert!(mapping.tags.contains(&"license:by-4.0".to_string()));
    }

    #[test]
    fn glob_matching_is_width_aware() {
        assert!(glob_match("*.flac", "show/track01.flac"));
        assert!(glob_match("show/*.txt", "SHOW/notes.txt"));
        assert!(!glob_match("*.pdf", "notes.txt"));
        assert!(glob_match("a?c", "abc"));
    }
}
