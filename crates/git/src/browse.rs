//! Read-only repository browsing through short-lived `git` subprocesses.
//!
//! Results are cached by `<bare path>:<head sha>`; a new snapshot changes the
//! key, so the cache never needs explicit invalidation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use parking_lot::Mutex;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

use crate::error::{GitError, Result};

static CACHE: Mutex<Option<HashMap<String, Arc<BrowseData>>>> = Mutex::new(None);

const DATE: &[FormatItem<'static>] = format_description!("[year]-[month]-[day]");
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STDOUT_BYTES: usize = 256 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

fn parse_commit_line(line: &str) -> Option<CommitEntry> {
    let mut parts = line.split('\0');
    let sha = parts.next().filter(|value| !value.is_empty())?;
    let message = parts.next().unwrap_or_default();
    let author = parts.next().unwrap_or_default();
    let date = parts
        .next()
        .and_then(|stamp| stamp.parse::<i64>().ok())
        .map(format_date)
        .unwrap_or_default();
    Some(CommitEntry {
        sha: sha.to_string(),
        message: message.to_string(),
        author: author.to_string(),
        date,
    })
}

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

/// One page of commits from `head`, newest first.
pub async fn commit_log(
    binary: &Path,
    bare: &Path,
    head: &str,
    skip: u32,
    limit: u32,
) -> Result<Vec<CommitEntry>> {
    let skip = skip.min(100_000).to_string();
    let limit = limit.clamp(1, 100).to_string();
    let output = run(
        binary,
        bare,
        &[
            "log",
            "--skip",
            &skip,
            "-n",
            &limit,
            "--format=%H%x00%s%x00%an%x00%ct",
            "--end-of-options",
            head,
        ],
    )
    .await?;
    Ok(output.lines().filter_map(parse_commit_line).collect())
}

/// One commit's metadata, body without the subject, and diffstat. `rev` is
/// restricted to a hex object name and resolved to a commit object first.
pub async fn commit_detail(binary: &Path, bare: &Path, rev: &str) -> Result<CommitDetail> {
    if rev.is_empty() || rev.len() > 64 || !rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GitError::InvalidReference(rev.to_string()));
    }
    if !bare.join("HEAD").exists() {
        return Err(GitError::NotFound(
            "repository mirror is not present".to_string(),
        ));
    }
    let commit_rev = format!("{rev}^{{commit}}");
    let resolved = match run_bounded(
        binary,
        bare,
        &["rev-parse", "--verify", "--end-of-options", &commit_rev],
        MAX_STDOUT_BYTES,
        GIT_TIMEOUT,
    )
    .await
    {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        Ok(_) | Err(GitError::GitCommand { .. }) => {
            return Err(GitError::NotFound(format!("commit {rev}")));
        }
        Err(err) => return Err(err),
    };
    let summary = run_bounded(
        binary,
        bare,
        &[
            "show",
            "-s",
            "--no-ext-diff",
            "--format=%H%x00%s%x00%an%x00%ct%x00%b",
            "--end-of-options",
            &resolved,
        ],
        MAX_STDOUT_BYTES,
        GIT_TIMEOUT,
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
    let stat = run_bounded(
        binary,
        bare,
        &[
            "show",
            "--stat",
            "--no-ext-diff",
            "--format=",
            "--end-of-options",
            &resolved,
        ],
        MAX_STDOUT_BYTES,
        GIT_TIMEOUT,
    )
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

async fn run_bounded(
    binary: &Path,
    cwd: &Path,
    args: &[&str],
    max_stdout: usize,
    timeout: Duration,
) -> Result<String> {
    let work = async {
        let mut command = crate::mirror::git_in(binary, cwd);
        command
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|err| GitError::Io {
            path: PathBuf::from(binary),
            source: err,
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            GitError::Provider("git child process has no stdout pipe".to_string())
        })?;
        let mut stderr = child.stderr.take().ok_or_else(|| {
            GitError::Provider("git child process has no stderr pipe".to_string())
        })?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let read_out = async {
            let mut buf = [0u8; 8192];
            loop {
                let n = stdout.read(&mut buf).await.map_err(|err| GitError::Io {
                    path: PathBuf::from(binary),
                    source: err,
                })?;
                if n == 0 {
                    break;
                }
                if out.len() < max_stdout {
                    let room = max_stdout - out.len();
                    out.extend_from_slice(&buf[..n.min(room)]);
                }
            }
            Ok::<(), GitError>(())
        };
        let read_err = async {
            let mut buf = [0u8; 8192];
            loop {
                let n = stderr.read(&mut buf).await.map_err(|err| GitError::Io {
                    path: PathBuf::from(binary),
                    source: err,
                })?;
                if n == 0 {
                    break;
                }
                if err.len() < MAX_STDERR_BYTES {
                    let room = MAX_STDERR_BYTES - err.len();
                    err.extend_from_slice(&buf[..n.min(room)]);
                }
            }
            Ok::<(), GitError>(())
        };
        let (out_res, err_res) = tokio::join!(read_out, read_err);
        out_res?;
        err_res?;
        let status = child.wait().await.map_err(|err| GitError::Io {
            path: PathBuf::from(binary),
            source: err,
        })?;
        if !status.success() {
            return Err(GitError::GitCommand {
                command: format!(
                    "{} -C {} {}",
                    binary.display(),
                    cwd.display(),
                    args.join(" ")
                ),
                message: String::from_utf8_lossy(&err).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&out).trim_end().to_string())
    };
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| GitError::Provider("git command timed out".to_string()))?
}

async fn run(binary: &Path, cwd: &Path, args: &[&str]) -> Result<String> {
    let output = crate::mirror::git_in(binary, cwd)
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
