//! Read-only repository browsing through short-lived `git` subprocesses.
//!
//! Results are cached by `<bare path>:<head sha>`; a new snapshot changes the
//! key, so the cache never needs explicit invalidation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use parking_lot::Mutex;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use tokio::process::Command;

use crate::error::{GitError, Result};

static CACHE: Mutex<Option<HashMap<String, Arc<BrowseData>>>> = Mutex::new(None);

const DATE: &[FormatItem<'static>] = format_description!("[year]-[month]-[day]");

#[derive(Debug, Clone, Default)]
pub struct TreeEntry {
    pub name: String,
    pub dir: bool,
    pub message: String,
    pub date: String,
}

#[derive(Debug, Clone, Default)]
pub struct CommitEntry {
    pub sha: String,
    pub message: String,
    pub author: String,
    pub date: String,
}

#[derive(Debug, Clone, Default)]
pub struct BrowseData {
    pub head: String,
    pub commit_count: u32,
    pub head_message: String,
    pub head_author: String,
    pub head_date: String,
    pub tree: Vec<TreeEntry>,
    pub commits: Vec<CommitEntry>,
    pub readme: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CommitDetail {
    pub sha: String,
    pub message: String,
    pub author: String,
    pub date: String,
    pub body: String,
    pub stat: String,
}

pub fn cache_key(binary: &Path, bare: &Path, head: &str) -> String {
    format!("{}:{}:{head}", binary.display(), bare.display())
}

pub async fn overview(binary: &Path, bare: &Path, head: &str) -> Result<Arc<BrowseData>> {
    let key = cache_key(binary, bare, head);
    if let Some(cached) = CACHE.lock().as_ref().and_then(|map| map.get(&key).cloned()) {
        return Ok(cached);
    }
    let data = Arc::new(load(binary, bare, head).await?);
    let mut guard = CACHE.lock();
    guard
        .get_or_insert_with(HashMap::new)
        .insert(key, data.clone());
    Ok(data)
}

async fn load(binary: &Path, bare: &Path, head: &str) -> Result<BrowseData> {
    let mut data = BrowseData {
        head: head.to_string(),
        ..BrowseData::default()
    };

    let commits = run(
        binary,
        bare,
        &["log", "-n", "8", "--format=%H%x00%s%x00%an%x00%ct", head],
    )
    .await?;
    for line in commits.lines() {
        let mut parts = line.split('\0');
        let sha = parts.next().unwrap_or_default().to_string();
        let message = parts.next().unwrap_or_default().to_string();
        let author = parts.next().unwrap_or_default().to_string();
        let date = parts
            .next()
            .and_then(|stamp| stamp.parse::<i64>().ok())
            .map(format_date)
            .unwrap_or_default();
        data.commits.push(CommitEntry {
            sha,
            message,
            author,
            date,
        });
    }
    if let Some(first) = data.commits.first() {
        data.head_message = first.message.clone();
        data.head_author = first.author.clone();
        data.head_date = first.date.clone();
    }
    data.commit_count = run(binary, bare, &["rev-list", "--count", head])
        .await
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(data.commits.len() as u32);

    let tree = run(binary, bare, &["ls-tree", head]).await?;
    for line in tree.lines().take(30) {
        let Some((meta, name)) = line.split_once('\t') else {
            continue;
        };
        let dir = meta.split_whitespace().nth(1) == Some("tree");
        let (message, date) = if dir {
            (String::new(), String::new())
        } else {
            let detail = run(
                binary,
                bare,
                &["log", "-1", "--format=%s%x00%ct", head, "--", name],
            )
            .await
            .unwrap_or_default();
            let mut parts = detail.split('\0');
            let message = parts.next().unwrap_or_default().to_string();
            let date = parts
                .next()
                .and_then(|stamp| stamp.parse::<i64>().ok())
                .map(format_date)
                .unwrap_or_default();
            (message, date)
        };
        data.tree.push(TreeEntry {
            name: name.to_string(),
            dir,
            message,
            date,
        });
    }

    for candidate in ["README.md", "README", "readme.md"] {
        let path = format!("{head}:{candidate}");
        if let Ok(text) = run(binary, bare, &["show", &path]).await {
            data.readme = Some(text.chars().take(4000).collect());
            break;
        }
    }

    Ok(data)
}

/// One commit's metadata, full message and diffstat. `rev` is restricted to a
/// hex object name so it can never be parsed as a git option.
pub async fn commit_detail(binary: &Path, bare: &Path, rev: &str) -> Result<CommitDetail> {
    if rev.is_empty() || rev.len() > 64 || !rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GitError::InvalidReference(rev.to_string()));
    }
    let summary = run(
        binary,
        bare,
        &["show", "-s", "--format=%H%x00%s%x00%an%x00%ct%x00%B", rev],
    )
    .await?;
    let mut parts = summary.splitn(5, '\0');
    let sha = parts.next().unwrap_or_default().to_string();
    let message = parts.next().unwrap_or_default().to_string();
    let author = parts.next().unwrap_or_default().to_string();
    let date = parts
        .next()
        .and_then(|stamp| stamp.parse::<i64>().ok())
        .map(format_date)
        .unwrap_or_default();
    let body = parts.next().unwrap_or_default().trim().to_string();
    let stat = run(binary, bare, &["show", "--stat", "--format=", rev])
        .await
        .unwrap_or_default()
        .trim()
        .to_string();
    Ok(CommitDetail {
        sha,
        message,
        author,
        date,
        body,
        stat,
    })
}

fn format_date(stamp: i64) -> String {
    OffsetDateTime::from_unix_timestamp(stamp)
        .ok()
        .and_then(|dt| dt.format(DATE).ok())
        .unwrap_or_default()
}

async fn run(binary: &Path, cwd: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new(binary)
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|err| GitError::Io {
            path: PathBuf::from(binary),
            source: err,
        })?;
    if !output.status.success() {
        return Err(GitError::GitCommand {
            command: format!(
                "{} -C {} {}",
                binary.display(),
                cwd.display(),
                args.join(" ")
            ),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string())
}
