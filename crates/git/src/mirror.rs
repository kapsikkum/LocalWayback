//! Shelling out to the `git` binary. Argv arrays only, never a shell.
//!
//! Mirroring deliberately uses the real binary rather than a reimplementation:
//! bundles, refs, replace refs and protocol quirks stay faithful.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

use crate::error::{GitError, Result};

/// One entry in a repository directory listing.
#[derive(Debug, Clone)]
pub struct DirNode {
    pub name: String,
    pub dir: bool,
    pub size: u64,
}
use crate::policy::GitPolicy;

/// A `git` command that runs inside `repo`.
///
/// Mirrors belong to LocalWayback, but the directory owner can differ from the
/// service user after a restore, a volume move or a uid change. Git then refuses
/// to touch the repository ("detected dubious ownership"), so each command
/// trusts exactly the repository it runs in.
pub(crate) fn git_in(binary: &Path, repo: &Path) -> Command {
    let mut safe = std::ffi::OsString::from("safe.directory=");
    safe.push(repo);
    let mut command = Command::new(binary);
    command.arg("-c").arg(safe).arg("-C").arg(repo);
    command
}

#[derive(Debug, Clone)]
pub struct Mirror {
    binary: PathBuf,
    policy: GitPolicy,
}

#[derive(Debug, Clone)]
pub struct RefMap {
    pub head_sha: Option<String>,
    pub default_branch: Option<String>,
    pub refs: serde_json::Value,
}

impl Mirror {
    /// A mirror under the default policy: no local paths.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self::with_policy(binary, GitPolicy::default())
    }

    pub fn with_policy(binary: impl Into<PathBuf>, policy: GitPolicy) -> Self {
        Self {
            binary: binary.into(),
            policy,
        }
    }

    pub fn policy(&self) -> &GitPolicy {
        &self.policy
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }

    async fn command(&self, args: &[&str], cwd: Option<&Path>) -> Result<String> {
        let mut command = match cwd {
            Some(cwd) => git_in(&self.binary, cwd),
            None => Command::new(&self.binary),
        };
        command
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "true")
            .env("GIT_ALLOW_PROTOCOL", self.policy.allow_protocol_env())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = command.output().await.map_err(|err| GitError::Io {
            path: self.binary.clone(),
            source: err,
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let command_line = format_git_command(&self.binary, args, cwd);
            return Err(GitError::GitCommand {
                command: command_line,
                message: if stderr.is_empty() {
                    format!("exited with {}", output.status)
                } else {
                    stderr
                },
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    async fn command_optional(&self, args: &[&str], cwd: Option<&Path>) -> Result<Option<String>> {
        let mut command = match cwd {
            Some(cwd) => git_in(&self.binary, cwd),
            None => Command::new(&self.binary),
        };
        command
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "true")
            .env("GIT_ALLOW_PROTOCOL", self.policy.allow_protocol_env())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = command.output().await.map_err(|err| GitError::Io {
            path: self.binary.clone(),
            source: err,
        })?;
        if output.status.success() {
            Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_string(),
            ))
        } else {
            Ok(None)
        }
    }

    /// Clone a bare mirror if it does not exist yet; otherwise update it.
    pub async fn sync(&self, upstream_url: &str, bare: &Path) -> Result<()> {
        // Rows registered before the policy existed are re-checked here.
        self.policy.check_url(upstream_url)?;
        if bare.join("HEAD").exists() {
            self.command(&["remote", "update", "--prune"], Some(bare))
                .await?;
            self.command(&["gc", "--auto"], Some(bare)).await?;
            return Ok(());
        }
        if let Some(parent) = bare.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| GitError::io(parent, err))?;
        }
        let bare_text = bare.to_string_lossy().to_string();
        // `--` stops a hostile URL such as `--upload-pack=...` from being read as an option.
        self.command(&["clone", "--mirror", "--", upstream_url, &bare_text], None)
            .await?;
        Ok(())
    }

    pub async fn head(&self, bare: &Path) -> Result<Option<String>> {
        self.command_optional(&["rev-parse", "HEAD"], Some(bare))
            .await
    }

    pub async fn default_branch(&self, bare: &Path) -> Result<Option<String>> {
        self.command_optional(&["symbolic-ref", "--short", "HEAD"], Some(bare))
            .await
    }

    /// All refs, tags and replace refs as a JSON object keyed by ref name.
    pub async fn refs(&self, bare: &Path) -> Result<RefMap> {
        let output = self
            .command(
                &["for-each-ref", "--format=%(refname)%00%(objectname)"],
                Some(bare),
            )
            .await?;
        let mut map = serde_json::Map::new();
        for line in output.lines() {
            if let Some((name, object)) = line.split_once('\0') {
                map.insert(name.to_string(), serde_json::Value::String(object.into()));
            }
        }
        Ok(RefMap {
            head_sha: self.head(bare).await?,
            default_branch: self.default_branch(bare).await?,
            refs: serde_json::Value::Object(map),
        })
    }

    /// Write a full-history bundle to `path`.
    pub async fn bundle(&self, bare: &Path, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| GitError::io(parent, err))?;
        }
        // Git runs inside the mirror, so a relative data directory would be
        // looked up from there.
        let path = std::path::absolute(path).map_err(|err| GitError::io(path, err))?;
        let path_text = path.to_string_lossy().to_string();
        self.command(&["bundle", "create", &path_text, "--all"], Some(bare))
            .await?;
        Ok(())
    }

    /// Is `ancestor` reachable from `descendant`? Used to flag force-pushes.
    pub async fn is_ancestor(&self, bare: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
        let mut command = git_in(&self.binary, bare);
        command
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = command.status().await.map_err(|err| GitError::Io {
            path: self.binary.clone(),
            source: err,
        })?;
        Ok(status.success())
    }

    /// One directory level at a revision, including blob sizes.
    pub async fn list_dir(&self, bare: &Path, rev: &str, path: &str) -> Result<Vec<DirNode>> {
        let spec = if path.is_empty() {
            rev.to_string()
        } else {
            format!("{rev}:{path}")
        };
        let output = self
            .command(&["ls-tree", "-l", "-z", &spec], Some(bare))
            .await?;
        let mut entries = Vec::new();
        for record in output.split('\0').filter(|record| !record.is_empty()) {
            let Some((meta, name)) = record.split_once('\t') else {
                continue;
            };
            let fields: Vec<&str> = meta.split_whitespace().collect();
            let dir = fields.get(1) == Some(&"tree");
            let size = fields
                .get(3)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            entries.push(DirNode {
                name: name.to_string(),
                dir,
                size,
            });
        }
        Ok(entries)
    }

    /// Byte size of one blob at a revision.
    pub async fn file_size(&self, bare: &Path, rev: &str, path: &str) -> Result<u64> {
        let spec = format!("{rev}:{path}");
        let output = self.command(&["cat-file", "-s", &spec], Some(bare)).await?;
        output
            .trim()
            .parse::<u64>()
            .map_err(|_| GitError::Provider(format!("git returned a bad size for {path}")))
    }

    /// File names at a revision, recursively. Used for wiki page listings.
    pub async fn list_files(&self, bare: &Path, rev: &str) -> Result<Vec<String>> {
        let output = self
            .command(&["ls-tree", "-r", "--name-only", rev], Some(bare))
            .await?;
        Ok(output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Read one text file at a revision. Wiki pages are Markdown; invalid UTF-8
    /// is replaced rather than failing the whole sync.
    pub async fn show_file(&self, bare: &Path, rev: &str, path: &str) -> Result<String> {
        let spec = format!("{rev}:{path}");
        self.command(&["show", &spec], Some(bare)).await
    }

    /// `git rev-parse --all` output, sorted. Used by restore tests.
    pub async fn all_revisions(&self, repo: &Path) -> Result<Vec<String>> {
        let output = self.command(&["rev-parse", "--all"], Some(repo)).await?;
        let mut lines: Vec<String> = output
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
        lines.sort();
        Ok(lines)
    }
}

fn format_git_command(binary: &Path, args: &[&str], cwd: Option<&Path>) -> String {
    let mut out = binary.display().to_string();
    if let Some(cwd) = cwd {
        out.push_str(&format!(" -C {}", cwd.display()));
    }
    for arg in args {
        out.push(' ');
        out.push_str(arg);
    }
    out
}
