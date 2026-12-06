//! Orchestration: mirror a repository, snapshot it, and archive its threads.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use localwayback_core::config::Config;
use localwayback_core::ids::{new_id, now_ms};
use localwayback_core::repos::audit;
use localwayback_storage::StorageRouter;
use localwayback_storage::router::BlobMeta;
use sqlx::AnyPool;
use tracing::{info, warn};

use crate::error::{GitError, Result};
use crate::github::{
    AttachmentFetch, DiscussionPage, GitHubClient, JsonResponse, is_github_upstream, parse_comment,
    parse_discussion, parse_issue, parse_release,
};
use crate::mirror::{DirNode, Mirror};
use crate::model::{
    GitRepoRecord, GitSourceRecord, ParsedThread, SnapshotOutcome, ThreadSyncOutcome,
    WikiSyncOutcome, stable_local_number, wiki_slug,
};
use crate::policy::GitPolicy;
use crate::store;

const PAGE_LIMIT: u32 = 20;

/// Per-source switches, stored in `git_sources.options_json`. They default to
/// false so a mirror never makes extra provider calls unless the operator opts in.
#[derive(Debug, Default, serde::Deserialize)]
struct SourceOptions {
    #[serde(default)]
    include_releases: bool,
    #[serde(default)]
    include_wiki: bool,
    #[serde(default)]
    include_discussions: bool,
}

fn source_options(source: &GitSourceRecord) -> SourceOptions {
    serde_json::from_str(&source.options_json).unwrap_or_default()
}

#[derive(Clone)]
pub struct GitSettings {
    pub binary: PathBuf,
    pub github_api_base: String,
    pub token: Option<String>,
    pub max_attachment_bytes: u64,
    pub policy: GitPolicy,
}

impl std::fmt::Debug for GitSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitSettings")
            .field("binary", &self.binary)
            .field("github_api_base", &self.github_api_base)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("max_attachment_bytes", &self.max_attachment_bytes)
            .field("policy", &self.policy)
            .finish()
    }
}

impl GitSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            binary: config.git.binary.clone(),
            github_api_base: config.git.github_api_base.clone(),
            token: std::env::var("GIT_TOKEN").ok(),
            max_attachment_bytes: config.git.max_attachment_bytes,
            policy: GitPolicy::from_config(&config.git),
        }
    }
}

/// A file read from the mirrored head.
#[derive(Debug, Clone)]
pub struct FileView {
    pub text: String,
    pub size: u64,
    pub truncated: bool,
    pub binary: bool,
}

fn check_tree_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return Ok(());
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(GitError::InvalidReference(path.to_string()));
    }
    Ok(())
}

#[derive(Clone)]
pub struct GitService {
    pool: AnyPool,
    router: Arc<StorageRouter>,
    data_dir: PathBuf,
    settings: GitSettings,
    mirror: Mirror,
}

impl GitService {
    pub fn new(
        pool: AnyPool,
        router: Arc<StorageRouter>,
        data_dir: impl Into<PathBuf>,
        settings: GitSettings,
    ) -> Self {
        let mirror = Mirror::with_policy(settings.binary.clone(), settings.policy.clone());
        Self {
            pool,
            router,
            data_dir: data_dir.into(),
            settings,
            mirror,
        }
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn bare_path(&self, repo_id: &str) -> PathBuf {
        self.data_dir.join("git").join(format!("{repo_id}.git"))
    }

    /// Resolve the mirrored head, falling back to the latest snapshot.
    async fn head_rev(&self, repo_id: &str) -> Result<String> {
        let repo = self.repo(repo_id).await?;
        if let Some(head) = repo.last_commit_sha {
            return Ok(head);
        }
        store::latest_snapshot(&self.pool, repo_id)
            .await?
            .map(|snapshot| snapshot.head_sha)
            .ok_or_else(|| GitError::Provider("repository has no mirrored head".to_string()))
    }

    /// One directory level at the mirrored head.
    pub async fn list_dir(&self, repo_id: &str, path: &str) -> Result<Vec<DirNode>> {
        check_tree_path(path)?;
        let head = self.head_rev(repo_id).await?;
        self.mirror
            .list_dir(&self.bare_path(repo_id), &head, path)
            .await
    }

    /// Read a text file at the mirrored head, refusing large or binary files.
    pub async fn read_file(&self, repo_id: &str, path: &str, max_bytes: u64) -> Result<FileView> {
        check_tree_path(path)?;
        let head = self.head_rev(repo_id).await?;
        let bare = self.bare_path(repo_id);
        let size = self.mirror.file_size(&bare, &head, path).await?;
        if size > max_bytes {
            return Ok(FileView {
                text: String::new(),
                size,
                truncated: true,
                binary: false,
            });
        }
        let text = self.mirror.show_file(&bare, &head, path).await?;
        let binary = text.as_bytes().iter().take(8192).any(|byte| *byte == 0);
        Ok(FileView {
            text,
            size,
            truncated: false,
            binary,
        })
    }

    /// Register a repository URL under a named source (creating it if needed).
    pub async fn add_repository(&self, url: &str, source_name: &str) -> Result<(String, bool)> {
        self.settings.policy.check_url(url)?;
        let (owner, name) = parse_repo_url_with(url, &self.settings.policy)
            .ok_or_else(|| GitError::InvalidReference(url.to_string()))?;
        let source_id = store::create_source(&self.pool, source_name, Some(url)).await?;
        let existing = store::repo_by_path(&self.pool, &source_id, &owner, &name).await?;
        if let Some(existing) = existing {
            return Ok((existing.id, false));
        }
        let repo_id = new_id();
        let bare_key = format!("git/{repo_id}.git");
        let repo_id =
            store::create_repo(&self.pool, &source_id, &owner, &name, url, &bare_key).await?;
        Ok((repo_id, true))
    }

    pub async fn source(&self, id: &str) -> Result<GitSourceRecord> {
        store::get_source(&self.pool, id)
            .await?
            .ok_or_else(|| GitError::Provider(format!("git source {id} not found")))
    }

    pub async fn repo(&self, id: &str) -> Result<GitRepoRecord> {
        store::get_repo(&self.pool, id)
            .await?
            .ok_or_else(|| GitError::Provider(format!("git repo {id} not found")))
    }

    // ------------------------------------------------------------ mirroring

    /// Clone or update a bare mirror, then snapshot it as a bundle.
    ///
    /// A second sync at the same head touches `last_fetch_at` and uploads
    /// nothing. A force-push creates a new snapshot and keeps the old one.
    pub async fn sync_repo(&self, repo_id: &str) -> Result<SnapshotOutcome> {
        let repo = self.repo(repo_id).await?;
        let bare = self.bare_path(repo_id);
        if let Err(err) = self.mirror.sync(&repo.upstream_url, &bare).await {
            let message = err.to_string();
            store::record_failure(&self.pool, repo_id, &message).await?;
            return Err(err);
        }

        let head_sha = self.mirror.head(&bare).await?;
        let refs = self.mirror.refs(&bare).await?;
        let default_branch = refs.default_branch.clone();
        let latest = store::latest_snapshot(&self.pool, repo_id).await?;

        let Some(head_sha) = head_sha else {
            store::update_repo_after_sync(&self.pool, repo_id, None, default_branch.as_deref())
                .await?;
            return Ok(SnapshotOutcome {
                snapshot_id: None,
                head_sha: String::new(),
                changed: false,
                bundle_blob_hash: None,
                size_bytes: 0,
                refs: refs.refs,
            });
        };

        if latest
            .as_ref()
            .is_some_and(|snapshot| snapshot.head_sha == head_sha)
        {
            store::update_repo_after_sync(
                &self.pool,
                repo_id,
                Some(&head_sha),
                default_branch.as_deref(),
            )
            .await?;
            info!(repo_id, head = %head_sha, "git mirror unchanged");
            return Ok(SnapshotOutcome {
                snapshot_id: latest.map(|snapshot| snapshot.id),
                head_sha,
                changed: false,
                bundle_blob_hash: None,
                size_bytes: 0,
                refs: refs.refs,
            });
        }

        let tmp_dir = self.data_dir.join("tmp");
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .map_err(|err| GitError::io(&tmp_dir, err))?;
        let bundle_path = tmp_dir.join(format!("git-{repo_id}-{}.bundle", new_id()));
        self.mirror.bundle(&bare, &bundle_path).await?;
        let stored = self.store_bundle(&bundle_path).await;
        let _ = tokio::fs::remove_file(&bundle_path).await;
        let stored = stored?;

        let rewritten = match &latest {
            Some(previous) if previous.head_sha != head_sha => !self
                .mirror
                .is_ancestor(&bare, &previous.head_sha, &head_sha)
                .await
                .unwrap_or(false),
            _ => false,
        };
        if rewritten {
            let detail = serde_json::json!({
                "previous_head": latest.as_ref().map(|snapshot| &snapshot.head_sha),
                "new_head": head_sha,
            })
            .to_string();
            let _ = audit::append(
                &self.pool,
                "git_sync",
                "git_history_rewritten",
                Some("git_repo"),
                Some(repo_id),
                Some(&detail),
                None,
            )
            .await;
            warn!(
                repo_id,
                "git history was rewritten upstream; old snapshot retained"
            );
        }

        let snapshot_id = store::insert_snapshot(
            &self.pool,
            repo_id,
            &head_sha,
            &refs.refs.to_string(),
            Some(&stored.blob_hash),
            i64::try_from(stored.size_bytes).unwrap_or(i64::MAX),
            rewritten,
        )
        .await?;
        store::update_repo_after_sync(
            &self.pool,
            repo_id,
            Some(&head_sha),
            default_branch.as_deref(),
        )
        .await?;

        Ok(SnapshotOutcome {
            snapshot_id: Some(snapshot_id),
            head_sha,
            changed: true,
            bundle_blob_hash: Some(stored.blob_hash),
            size_bytes: stored.size_bytes,
            refs: refs.refs,
        })
    }

    async fn store_bundle(
        &self,
        path: &Path,
    ) -> Result<localwayback_storage::router::PlacementReceipt> {
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|err| GitError::io(path, err))?;
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|err| GitError::io(path, err))?;
        let outcome = self
            .router
            .place(Box::pin(file), "large", Some(metadata.len()), None)
            .await?;
        let receipt = self
            .router
            .persist(
                &outcome,
                &BlobMeta {
                    mime: Some("application/x-git-bundle".to_string()),
                    media_kind: "archive".to_string(),
                    format_id: Some("git-bundle".to_string()),
                },
            )
            .await?;
        Ok(receipt)
    }

    // --------------------------------------------------------------- threads

    pub async fn sync_threads(
        &self,
        repo_id: &str,
        cursor: Option<&str>,
    ) -> Result<ThreadSyncOutcome> {
        let repo = self.repo(repo_id).await?;
        let source = self.source(&repo.source_id).await?;
        if !is_github_upstream(&repo.upstream_url) {
            return Err(GitError::Provider(format!(
                "{} is not a GitHub repository; issue archival needs GitHub REST",
                repo.upstream_url
            )));
        }
        let token = self.token_for_source(&source).await?;
        let client = GitHubClient::new(
            &self.settings.github_api_base,
            token,
            self.settings.max_attachment_bytes,
        );
        let state = store::sync_state(&self.pool, repo_id, "issues").await?;
        let resuming = cursor.is_some();
        let mut page = cursor
            .and_then(|value| value.strip_prefix("page:"))
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(1);
        let since = state.last_synced_at.map(|stamp| stamp.saturating_sub(1000));
        let mut outcome = ThreadSyncOutcome::default();
        let mut seen_numbers = Vec::new();
        let mut first_etag: Option<String> = None;
        let mut last_rate = serde_json::Value::Null;
        let mut next_cursor: Option<String> = None;

        while page <= PAGE_LIMIT {
            let etag = if page == 1 {
                state.etag.as_deref()
            } else {
                None
            };
            let response = client
                .issues(&repo.owner, &repo.name, etag, since, page)
                .await?;
            match response {
                JsonResponse::NotModified => {
                    outcome.not_modified = true;
                    store::put_sync_state(
                        &self.pool,
                        repo_id,
                        "issues",
                        state.etag.as_deref(),
                        Some(now_ms()),
                        None,
                        "not_modified",
                        None,
                        None,
                    )
                    .await?;
                    return Ok(outcome);
                }
                JsonResponse::NotFound => {
                    store::put_sync_state(
                        &self.pool,
                        repo_id,
                        "issues",
                        state.etag.as_deref(),
                        None,
                        None,
                        "not_found",
                        Some("repository returned 404"),
                        None,
                    )
                    .await?;
                    self.mark_repo_gone(repo_id).await?;
                    return Ok(outcome);
                }
                JsonResponse::Ok {
                    body,
                    etag,
                    next_page,
                    rate,
                } => {
                    if page == 1 {
                        first_etag = etag;
                    }
                    last_rate = rate.to_json();
                    let items = body.as_array().cloned().unwrap_or_default();
                    for item in &items {
                        let Some(parsed) = parse_issue(item) else {
                            continue;
                        };
                        seen_numbers.push(parsed.number);
                        match self
                            .archive_thread(&client, &repo, &parsed, &mut outcome)
                            .await
                        {
                            Ok(()) => {}
                            Err(err) => {
                                warn!(
                                    repo_id,
                                    number = parsed.number,
                                    error = %err,
                                    "git thread sync failed for one item"
                                );
                            }
                        }
                    }
                    outcome.fetched += items.len();
                    match next_page {
                        Some(next) => {
                            next_cursor = Some(format!("page:{next}"));
                            page = next;
                        }
                        None => {
                            next_cursor = None;
                            break;
                        }
                    }
                }
            }
        }

        if !resuming {
            outcome.vanished = self.verify_missing(&client, &repo, &seen_numbers).await?;
        }
        outcome.next_cursor = next_cursor.clone();

        store::put_sync_state(
            &self.pool,
            repo_id,
            "issues",
            first_etag.as_deref().or(state.etag.as_deref()),
            Some(now_ms()),
            next_cursor.as_deref(),
            "ok",
            None,
            Some(&last_rate.to_string()),
        )
        .await?;
        Ok(outcome)
    }

    /// Archive GitHub Discussions through GraphQL, with their first page of
    /// comments stored as `git_thread_events`.
    ///
    /// Off unless the source sets `include_discussions`; then no request is made.
    /// A missing token, a refused GraphQL call or disabled Discussions upstream
    /// is a recorded skip (`git_sync_state` kind `discussions`), never a failure
    /// of the repository mirror.
    pub async fn sync_discussions(&self, repo_id: &str) -> Result<ThreadSyncOutcome> {
        self.sync_discussions_with(repo_id, false).await
    }

    /// Like [`Self::sync_discussions`]; `force` overrides the source option for
    /// this one run (used by `localwayback git sync --discussions`).
    pub async fn sync_discussions_with(
        &self,
        repo_id: &str,
        force: bool,
    ) -> Result<ThreadSyncOutcome> {
        let repo = self.repo(repo_id).await?;
        let source = self.source(&repo.source_id).await?;
        if !force && !source_options(&source).include_discussions {
            store::put_sync_state(
                &self.pool,
                repo_id,
                "discussions",
                None,
                None,
                None,
                "disabled",
                None,
                None,
            )
            .await?;
            return Ok(ThreadSyncOutcome {
                skipped: Some("include_discussions is off for this source".to_string()),
                ..ThreadSyncOutcome::default()
            });
        }
        if !is_github_upstream(&repo.upstream_url) {
            return self
                .skip_discussions(
                    repo_id,
                    format!(
                        "{} is not a GitHub repository; discussion archival needs GitHub GraphQL",
                        repo.upstream_url
                    ),
                )
                .await;
        }
        let token = self.token_for_source(&source).await?;
        let client = GitHubClient::new(
            &self.settings.github_api_base,
            token,
            self.settings.max_attachment_bytes,
        );
        if !client.has_token() {
            return self
                .skip_discussions(
                    repo_id,
                    "include_discussions is set but no token is configured; \
                     GitHub GraphQL needs one (GIT_TOKEN or the source secret)"
                        .to_string(),
                )
                .await;
        }

        let mut outcome = ThreadSyncOutcome::default();
        let mut seen_numbers = Vec::new();
        let mut cursor: Option<String> = None;
        let mut last_rate = serde_json::Value::Null;
        let mut complete = false;
        for _ in 0..PAGE_LIMIT {
            let page = client
                .discussions(&repo.owner, &repo.name, cursor.as_deref())
                .await?;
            match page {
                DiscussionPage::Skipped { reason } => {
                    return self.skip_discussions(repo_id, reason).await;
                }
                DiscussionPage::Disabled => {
                    return self
                        .skip_discussions(
                            repo_id,
                            "the repository has Discussions disabled upstream; \
                             archived discussions are kept"
                                .to_string(),
                        )
                        .await;
                }
                DiscussionPage::NotFound => {
                    store::put_sync_state(
                        &self.pool,
                        repo_id,
                        "discussions",
                        None,
                        None,
                        None,
                        "not_found",
                        Some("GraphQL returned no repository for this token"),
                        None,
                    )
                    .await?;
                    outcome.skipped =
                        Some("GraphQL returned no repository for this token".to_string());
                    return Ok(outcome);
                }
                DiscussionPage::Ok {
                    nodes,
                    next_cursor,
                    rate,
                } => {
                    last_rate = rate.to_json();
                    outcome.fetched += nodes.len();
                    for node in &nodes {
                        let Some((parsed, comments)) = parse_discussion(node) else {
                            continue;
                        };
                        seen_numbers.push(parsed.number);
                        if let Err(err) = self
                            .archive_discussion(&client, &repo, &parsed, &comments, &mut outcome)
                            .await
                        {
                            warn!(
                                repo_id,
                                number = parsed.number,
                                error = %err,
                                "git discussion sync failed for one item"
                            );
                        }
                    }
                    match next_cursor {
                        Some(next) if cursor.as_deref() != Some(next.as_str()) => {
                            cursor = Some(next);
                        }
                        _ => {
                            complete = true;
                            break;
                        }
                    }
                }
            }
        }

        // A walk cut short by the page cap cannot tell "gone" from "not reached".
        if complete {
            for thread in store::threads(&self.pool, repo_id, "discussion").await? {
                if seen_numbers.contains(&thread.number) || thread.vanished_upstream != 0 {
                    continue;
                }
                store::mark_vanished(&self.pool, &thread.id).await?;
                outcome.vanished += 1;
                let detail = serde_json::json!({
                    "number": thread.number,
                    "title": thread.title,
                    "kind": "discussion",
                })
                .to_string();
                let _ = audit::append(
                    &self.pool,
                    "git_sync",
                    "git_thread_vanished",
                    Some("git_thread"),
                    Some(&thread.id),
                    Some(&detail),
                    None,
                )
                .await;
            }
        }
        store::put_sync_state(
            &self.pool,
            repo_id,
            "discussions",
            None,
            Some(now_ms()),
            None,
            if complete { "ok" } else { "truncated" },
            if complete {
                None
            } else {
                Some("page limit reached; vanished detection skipped")
            },
            Some(&last_rate.to_string()),
        )
        .await?;
        Ok(outcome)
    }

    async fn skip_discussions(&self, repo_id: &str, reason: String) -> Result<ThreadSyncOutcome> {
        warn!(repo_id, reason = %reason, "git discussion sync skipped");
        store::put_sync_state(
            &self.pool,
            repo_id,
            "discussions",
            None,
            None,
            None,
            "skipped",
            Some(&reason),
            None,
        )
        .await?;
        Ok(ThreadSyncOutcome {
            skipped: Some(reason),
            ..ThreadSyncOutcome::default()
        })
    }

    async fn archive_discussion(
        &self,
        client: &GitHubClient,
        repo: &GitRepoRecord,
        parsed: &ParsedThread,
        comments: &[crate::model::ParsedComment],
        outcome: &mut ThreadSyncOutcome,
    ) -> Result<()> {
        let snapshot_at = now_ms();
        let (thread_id, _) = store::upsert_thread(
            &self.pool,
            &repo.id,
            parsed,
            parsed.body.as_deref(),
            snapshot_at,
        )
        .await?;
        if let Some(body) = parsed.body.as_deref() {
            let (rewritten, archived, skipped) = self
                .process_attachments(client, repo, &thread_id, None, body)
                .await?;
            outcome.attachments_archived += archived;
            outcome.attachments_skipped += skipped;
            if rewritten != body {
                store::upsert_thread(&self.pool, &repo.id, parsed, Some(&rewritten), snapshot_at)
                    .await?;
            }
            store::upsert_event(
                &self.pool,
                &thread_id,
                "body",
                "body",
                parsed.author.as_deref(),
                Some(&rewritten),
                None,
                parsed.created_at,
                snapshot_at,
                0,
            )
            .await?;
        }
        let mut ordered: Vec<&crate::model::ParsedComment> = comments.iter().collect();
        ordered.sort_by_key(|comment| (comment.created_at, comment.external_id.clone()));
        for (index, comment) in ordered.iter().enumerate() {
            let raw_body = comment.body.as_deref().unwrap_or_default();
            let (rewritten, archived, skipped) = self
                .process_attachments(client, repo, &thread_id, None, raw_body)
                .await?;
            outcome.attachments_archived += archived;
            outcome.attachments_skipped += skipped;
            store::upsert_event(
                &self.pool,
                &thread_id,
                "comment",
                &format!("comment:{}", comment.external_id),
                comment.author.as_deref(),
                Some(&rewritten),
                None,
                comment.created_at,
                snapshot_at,
                i64::try_from(index).unwrap_or(0) + 1,
            )
            .await?;
        }
        outcome.updated += 1;
        Ok(())
    }

    /// Archive GitHub releases and (subject to the attachment policy) their assets.
    ///
    /// Release numbers come from the provider id, so a re-sync updates the same
    /// row. Releases that disappear upstream are flagged, never deleted.
    pub async fn sync_releases(&self, repo_id: &str) -> Result<ThreadSyncOutcome> {
        let repo = self.repo(repo_id).await?;
        let source = self.source(&repo.source_id).await?;
        if !source_options(&source).include_releases {
            store::put_sync_state(
                &self.pool, repo_id, "releases", None, None, None, "disabled", None, None,
            )
            .await?;
            return Ok(ThreadSyncOutcome::default());
        }
        if !is_github_upstream(&repo.upstream_url) {
            return Err(GitError::Provider(format!(
                "{} is not a GitHub repository; release archival needs GitHub REST",
                repo.upstream_url
            )));
        }
        let token = self.token_for_source(&source).await?;
        let client = GitHubClient::new(
            &self.settings.github_api_base,
            token,
            self.settings.max_attachment_bytes,
        );
        let state = store::sync_state(&self.pool, repo_id, "releases").await?;
        let mut page = 1;
        let mut outcome = ThreadSyncOutcome::default();
        let mut seen_numbers = Vec::new();
        let mut first_etag: Option<String> = None;
        let mut last_rate = serde_json::Value::Null;

        while page <= PAGE_LIMIT {
            let etag = if page == 1 {
                state.etag.as_deref()
            } else {
                None
            };
            let response = client.releases(&repo.owner, &repo.name, etag, page).await?;
            match response {
                JsonResponse::NotModified => {
                    outcome.not_modified = true;
                    store::put_sync_state(
                        &self.pool,
                        repo_id,
                        "releases",
                        state.etag.as_deref(),
                        Some(now_ms()),
                        None,
                        "not_modified",
                        None,
                        None,
                    )
                    .await?;
                    return Ok(outcome);
                }
                JsonResponse::NotFound => {
                    store::put_sync_state(
                        &self.pool,
                        repo_id,
                        "releases",
                        state.etag.as_deref(),
                        None,
                        None,
                        "not_found",
                        Some("repository returned 404"),
                        None,
                    )
                    .await?;
                    self.mark_repo_gone(repo_id).await?;
                    return Ok(outcome);
                }
                JsonResponse::Ok {
                    body,
                    etag,
                    next_page,
                    rate,
                } => {
                    if page == 1 {
                        first_etag = etag;
                    }
                    last_rate = rate.to_json();
                    let items = body.as_array().cloned().unwrap_or_default();
                    for item in &items {
                        let Some(parsed) = parse_release(item) else {
                            continue;
                        };
                        seen_numbers.push(parsed.number);
                        match store::upsert_thread(
                            &self.pool,
                            repo_id,
                            &parsed,
                            parsed.body.as_deref(),
                            now_ms(),
                        )
                        .await
                        {
                            Ok((thread_id, _)) => {
                                outcome.updated += 1;
                                match self
                                    .archive_release_assets(&client, &thread_id, &parsed.raw)
                                    .await
                                {
                                    Ok((archived, skipped)) => {
                                        outcome.attachments_archived += archived;
                                        outcome.attachments_skipped += skipped;
                                    }
                                    Err(err) => warn!(
                                        repo_id,
                                        release = %parsed.number,
                                        error = %err,
                                        "release assets could not be archived"
                                    ),
                                }
                            }
                            Err(err) => warn!(
                                repo_id,
                                release = %parsed.number,
                                error = %err,
                                "release sync failed for one item"
                            ),
                        }
                    }
                    outcome.fetched += items.len();
                    match next_page {
                        Some(next) if next > page && next <= PAGE_LIMIT => page = next,
                        _ => break,
                    }
                }
            }
        }

        for thread in store::threads(&self.pool, repo_id, "release").await? {
            if seen_numbers.contains(&thread.number) || thread.vanished_upstream != 0 {
                continue;
            }
            store::mark_vanished(&self.pool, &thread.id).await?;
            outcome.vanished += 1;
            let detail = serde_json::json!({
                "number": thread.number,
                "title": thread.title,
                "kind": "release",
            })
            .to_string();
            let _ = audit::append(
                &self.pool,
                "git_sync",
                "git_thread_vanished",
                Some("git_thread"),
                Some(&thread.id),
                Some(&detail),
                None,
            )
            .await;
        }

        store::put_sync_state(
            &self.pool,
            repo_id,
            "releases",
            first_etag.as_deref().or(state.etag.as_deref()),
            Some(now_ms()),
            None,
            "ok",
            None,
            Some(&last_rate.to_string()),
        )
        .await?;
        Ok(outcome)
    }

    async fn archive_release_assets(
        &self,
        client: &GitHubClient,
        thread_id: &str,
        raw: &serde_json::Value,
    ) -> Result<(usize, usize)> {
        let assets = raw
            .get("assets")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut archived = 0;
        let mut skipped = 0;
        for asset in &assets {
            let url = asset
                .get("browser_download_url")
                .and_then(serde_json::Value::as_str)
                .or_else(|| asset.get("url").and_then(serde_json::Value::as_str))
                .unwrap_or_default();
            let name = asset
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("release asset");
            let size = asset.get("size").and_then(serde_json::Value::as_u64);
            if url.is_empty() {
                store::upsert_attachment(
                    &self.pool,
                    thread_id,
                    None,
                    name,
                    None,
                    "",
                    size.and_then(|size| i64::try_from(size).ok()),
                    "skipped",
                    Some("release asset has no download URL"),
                )
                .await?;
                skipped += 1;
                continue;
            }
            if let Some(existing) = store::attachment_for_url(&self.pool, thread_id, url).await?
                && existing.status == "archived"
            {
                archived += 1;
                continue;
            }
            if !client.allows_asset_url(url) {
                store::upsert_attachment(
                    &self.pool,
                    thread_id,
                    None,
                    name,
                    None,
                    url,
                    size.and_then(|size| i64::try_from(size).ok()),
                    "skipped",
                    Some("release asset host is not the provider"),
                )
                .await?;
                skipped += 1;
                continue;
            }
            if let Some(size) = size
                && size > client.max_attachment_bytes()
            {
                let reason = format!(
                    "release asset is {size} bytes, over the {} byte cap",
                    client.max_attachment_bytes()
                );
                store::upsert_attachment(
                    &self.pool,
                    thread_id,
                    None,
                    name,
                    None,
                    url,
                    i64::try_from(size).ok(),
                    "skipped",
                    Some(&reason),
                )
                .await?;
                skipped += 1;
                continue;
            }
            match client.attachment(url).await {
                Ok(AttachmentFetch::Archived { bytes }) => {
                    let outcome = self
                        .router
                        .place(
                            Box::pin(std::io::Cursor::new(bytes.clone())),
                            "large",
                            Some(bytes.len() as u64),
                            None,
                        )
                        .await?;
                    self.router
                        .persist(
                            &outcome,
                            &BlobMeta {
                                mime: asset
                                    .get("content_type")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string),
                                media_kind: "archive".to_string(),
                                format_id: None,
                            },
                        )
                        .await?;
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        None,
                        name,
                        Some(&outcome.blob_hash),
                        url,
                        Some(i64::try_from(bytes.len()).unwrap_or(i64::MAX)),
                        "archived",
                        None,
                    )
                    .await?;
                    archived += 1;
                }
                Ok(AttachmentFetch::TooLarge { size }) => {
                    let reason = format!(
                        "release asset is {size} bytes, over the {} byte cap",
                        client.max_attachment_bytes()
                    );
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        None,
                        name,
                        None,
                        url,
                        i64::try_from(size).ok(),
                        "skipped",
                        Some(&reason),
                    )
                    .await?;
                    skipped += 1;
                }
                Ok(AttachmentFetch::Skipped { reason }) => {
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        None,
                        name,
                        None,
                        url,
                        size.and_then(|size| i64::try_from(size).ok()),
                        "skipped",
                        Some(&reason),
                    )
                    .await?;
                    skipped += 1;
                }
                Err(err) => {
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        None,
                        name,
                        None,
                        url,
                        size.and_then(|size| i64::try_from(size).ok()),
                        "failed",
                        Some(&err.to_string()),
                    )
                    .await?;
                }
            }
        }
        Ok((archived, skipped))
    }

    /// Mirror `<owner>/<repo>.wiki.git` and list its top-level `*.md` pages.
    ///
    /// A missing wiki is an ordinary outcome recorded in `git_sync_state`, not
    /// an error: many repositories never create one.
    pub async fn sync_wiki(&self, repo_id: &str) -> Result<WikiSyncOutcome> {
        let repo = self.repo(repo_id).await?;
        let source = self.source(&repo.source_id).await?;
        if !source_options(&source).include_wiki {
            store::put_sync_state(
                &self.pool, repo_id, "wiki", None, None, None, "disabled", None, None,
            )
            .await?;
            return Ok(WikiSyncOutcome::default());
        }
        let upstream = wiki_upstream_url(&repo.upstream_url);
        let bare = self
            .data_dir
            .join("git")
            .join("wiki")
            .join(format!("{repo_id}.git"));
        let snapshot_at = now_ms();
        if let Err(err) = self.mirror.sync(&upstream, &bare).await {
            let message = err.to_string();
            warn!(
                repo_id,
                upstream,
                error = %message,
                "wiki mirror is unavailable; repository sync continues"
            );
            store::put_sync_state(
                &self.pool,
                repo_id,
                "wiki",
                None,
                Some(snapshot_at),
                None,
                "missing",
                Some(&message),
                None,
            )
            .await?;
            return Ok(WikiSyncOutcome {
                available: false,
                missing_reason: Some(message),
                ..WikiSyncOutcome::default()
            });
        }

        let files = match self.mirror.list_files(&bare, "HEAD").await {
            Ok(files) => files,
            Err(err) => {
                let message = err.to_string();
                store::put_sync_state(
                    &self.pool,
                    repo_id,
                    "wiki",
                    None,
                    Some(snapshot_at),
                    None,
                    "error",
                    Some(&message),
                    None,
                )
                .await?;
                return Ok(WikiSyncOutcome {
                    available: false,
                    missing_reason: Some(message),
                    ..WikiSyncOutcome::default()
                });
            }
        };

        let mut pages: Vec<(String, String)> = files
            .into_iter()
            .filter_map(|path| {
                let name = path.strip_suffix(".md")?.to_string();
                if name.is_empty() || name.contains('/') || name.starts_with('_') {
                    return None;
                }
                Some((name, path))
            })
            .collect();
        pages.sort_by(|left, right| {
            left.0
                .to_ascii_lowercase()
                .cmp(&right.0.to_ascii_lowercase())
                .then_with(|| left.0.cmp(&right.0))
        });

        let mut outcome = WikiSyncOutcome {
            available: true,
            ..WikiSyncOutcome::default()
        };
        let mut seen_pages = Vec::new();
        for (name, path) in pages {
            let slug = wiki_slug(&name);
            if slug.is_empty() {
                continue;
            }
            let body = self
                .mirror
                .show_file(&bare, "HEAD", &path)
                .await
                .unwrap_or_default();
            let parsed = ParsedThread {
                number: stable_local_number(&name),
                external_id: Some(slug),
                kind: "wiki_page".to_string(),
                title: name.clone(),
                body: Some(body),
                state: Some("present".to_string()),
                author: None,
                labels: Vec::new(),
                milestone: None,
                created_at: None,
                updated_at: None,
                closed_at: None,
                comment_count: 0,
                raw: serde_json::json!({ "page": name.clone(), "path": path.clone() }),
            };
            store::upsert_thread(
                &self.pool,
                repo_id,
                &parsed,
                parsed.body.as_deref(),
                snapshot_at,
            )
            .await?;
            outcome.updated += 1;
            seen_pages.push(name);
        }
        outcome.pages = seen_pages.len();

        for thread in store::threads(&self.pool, repo_id, "wiki_page").await? {
            if seen_pages.iter().any(|name| name == &thread.title) || thread.vanished_upstream != 0
            {
                continue;
            }
            store::mark_vanished(&self.pool, &thread.id).await?;
            outcome.vanished += 1;
        }

        store::put_sync_state(
            &self.pool,
            repo_id,
            "wiki",
            None,
            Some(snapshot_at),
            None,
            "ok",
            None,
            None,
        )
        .await?;
        Ok(outcome)
    }

    async fn archive_thread(
        &self,
        client: &GitHubClient,
        repo: &GitRepoRecord,
        parsed: &crate::model::ParsedThread,
        outcome: &mut ThreadSyncOutcome,
    ) -> Result<()> {
        let snapshot_at = now_ms();
        let (thread_id, _) = store::upsert_thread(
            &self.pool,
            &repo.id,
            parsed,
            parsed.body.as_deref(),
            snapshot_at,
        )
        .await?;
        if let Some(body) = parsed.body.as_deref() {
            let (rewritten, archived, skipped) = self
                .process_attachments(client, repo, &thread_id, None, body)
                .await?;
            outcome.attachments_archived += archived;
            outcome.attachments_skipped += skipped;
            if rewritten != body {
                store::upsert_thread(&self.pool, &repo.id, parsed, Some(&rewritten), snapshot_at)
                    .await?;
            }
            store::upsert_event(
                &self.pool,
                &thread_id,
                "body",
                "body",
                parsed.author.as_deref(),
                Some(&rewritten),
                None,
                parsed.created_at,
                snapshot_at,
                0,
            )
            .await?;
        }

        if parsed.kind == "pull_request"
            && let Ok(JsonResponse::Ok { body, .. }) =
                client.pull(&repo.owner, &repo.name, parsed.number).await
        {
            let meta = serde_json::json!({
                "pull_request": body,
            });
            store::upsert_event(
                &self.pool,
                &thread_id,
                "pull_meta",
                "pull_meta",
                parsed.author.as_deref(),
                None,
                Some(&meta.to_string()),
                parsed.created_at,
                snapshot_at,
                1,
            )
            .await?;
        }

        if let JsonResponse::Ok { body, .. } = client
            .issue_comments(&repo.owner, &repo.name, parsed.number)
            .await?
        {
            let mut comments: Vec<_> = body
                .as_array()
                .map(|items| items.iter().filter_map(parse_comment).collect())
                .unwrap_or_default();
            comments.sort_by_key(|comment| (comment.created_at, comment.external_id.clone()));
            for (index, comment) in comments.iter().enumerate() {
                let (rewritten, archived, skipped) = self
                    .process_attachments(
                        client,
                        repo,
                        &thread_id,
                        None,
                        comment.body.as_deref().unwrap_or_default(),
                    )
                    .await?;
                outcome.attachments_archived += archived;
                outcome.attachments_skipped += skipped;
                let event_id = store::upsert_event(
                    &self.pool,
                    &thread_id,
                    "comment",
                    &format!("comment:{}", comment.external_id),
                    comment.author.as_deref(),
                    Some(if rewritten.is_empty() {
                        comment.body.as_deref().unwrap_or_default()
                    } else {
                        rewritten.as_str()
                    }),
                    None,
                    comment.created_at,
                    snapshot_at,
                    i64::try_from(index).unwrap_or(0) + 2,
                )
                .await?;
                if rewritten != comment.body.as_deref().unwrap_or_default() {
                    // Re-bind newly archived attachments to their comment.
                    let attachments = store::thread_attachments(&self.pool, &thread_id).await?;
                    for attachment in attachments {
                        if rewritten.contains(&attachment_id_path(&attachment.id))
                            && attachment.event_id.is_none()
                        {
                            store::upsert_attachment(
                                &self.pool,
                                &thread_id,
                                Some(&event_id),
                                &attachment.filename,
                                attachment.blob_hash.as_deref(),
                                &attachment.original_url,
                                attachment.size_bytes,
                                &attachment.status,
                                attachment.skip_reason.as_deref(),
                            )
                            .await?;
                        }
                    }
                }
            }
        }

        outcome.updated += 1;
        Ok(())
    }

    async fn process_attachments(
        &self,
        client: &GitHubClient,
        repo: &GitRepoRecord,
        thread_id: &str,
        event_id: Option<&str>,
        body: &str,
    ) -> Result<(String, usize, usize)> {
        let mut rewritten = body.to_string();
        let mut archived = 0;
        let mut skipped = 0;
        for url in attachment_urls(body, &self.settings.github_api_base) {
            let result = client.attachment(&url).await;
            let filename = attachment_filename(&url);
            match result {
                Ok(AttachmentFetch::Archived { bytes }) => {
                    let outcome = self
                        .router
                        .place(
                            Box::pin(std::io::Cursor::new(bytes.clone())),
                            "large",
                            Some(bytes.len() as u64),
                            None,
                        )
                        .await?;
                    self.router
                        .persist(
                            &outcome,
                            &BlobMeta {
                                mime: Some("application/octet-stream".to_string()),
                                media_kind: "other".to_string(),
                                format_id: None,
                            },
                        )
                        .await?;
                    let attachment_id = store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        event_id,
                        &filename,
                        Some(&outcome.blob_hash),
                        &url,
                        Some(i64::try_from(bytes.len()).unwrap_or(i64::MAX)),
                        "archived",
                        None,
                    )
                    .await?;
                    rewritten = rewritten.replace(
                        &url,
                        &format!(
                            "/git/{}/{}/{}/attachments/{}",
                            repo.source_name, repo.owner, repo.name, attachment_id
                        ),
                    );
                    archived += 1;
                }
                Ok(AttachmentFetch::TooLarge { size }) => {
                    let reason = format!(
                        "attachment is {size} bytes, over the {} byte cap",
                        client.max_attachment_bytes()
                    );
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        event_id,
                        &filename,
                        None,
                        &url,
                        Some(i64::try_from(size).unwrap_or(i64::MAX)),
                        "skipped",
                        Some(&reason),
                    )
                    .await?;
                    skipped += 1;
                }
                Ok(AttachmentFetch::Skipped { reason }) => {
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        event_id,
                        &filename,
                        None,
                        &url,
                        None,
                        "skipped",
                        Some(&reason),
                    )
                    .await?;
                    skipped += 1;
                }
                Err(err) => {
                    store::upsert_attachment(
                        &self.pool,
                        thread_id,
                        event_id,
                        &filename,
                        None,
                        &url,
                        None,
                        "failed",
                        Some(&err.to_string()),
                    )
                    .await?;
                }
            }
        }
        Ok((rewritten, archived, skipped))
    }

    async fn verify_missing(
        &self,
        client: &GitHubClient,
        repo: &GitRepoRecord,
        seen_numbers: &[i64],
    ) -> Result<usize> {
        let mut vanished = 0;
        for kind in ["issue", "pull_request"] {
            for thread in store::threads(&self.pool, &repo.id, kind).await? {
                if seen_numbers.contains(&thread.number) {
                    continue;
                }
                match client.issue(&repo.owner, &repo.name, thread.number).await {
                    Ok(JsonResponse::NotFound) => {
                        store::mark_vanished(&self.pool, &thread.id).await?;
                        vanished += 1;
                        let detail = serde_json::json!({
                            "number": thread.number,
                            "kind": kind,
                        })
                        .to_string();
                        let _ = audit::append(
                            &self.pool,
                            "git_sync",
                            "git_thread_vanished",
                            Some("git_thread"),
                            Some(&thread.id),
                            Some(&detail),
                            None,
                        )
                        .await;
                    }
                    Ok(JsonResponse::Ok { body, .. }) => {
                        if let Some(parsed) = parse_issue(&body) {
                            store::upsert_thread(
                                &self.pool,
                                &repo.id,
                                &parsed,
                                parsed.body.as_deref(),
                                now_ms(),
                            )
                            .await?;
                        }
                    }
                    Ok(JsonResponse::NotModified) => {}
                    Err(err) => warn!(
                        repo_id = %repo.id,
                        number = thread.number,
                        error = %err,
                        "could not verify vanished git thread"
                    ),
                }
            }
        }
        Ok(vanished)
    }

    async fn mark_repo_gone(&self, repo_id: &str) -> Result<()> {
        localwayback_core::db::query(
            "UPDATE git_repos SET deleted_upstream = 1, updated_at = ? WHERE id = ?",
        )
        .bind(now_ms())
        .bind(repo_id)
        .execute(&self.pool)
        .await?;
        let _ = audit::append(
            &self.pool,
            "git_sync",
            "git_repo_deleted_upstream",
            Some("git_repo"),
            Some(repo_id),
            None,
            None,
        )
        .await;
        Ok(())
    }

    async fn token_for_source(&self, source: &GitSourceRecord) -> Result<Option<String>> {
        if let Some(token) = &self.settings.token
            && !token.trim().is_empty()
        {
            return Ok(Some(token.clone()));
        }
        let Some(reference) = &source.token_secret_ref else {
            return Ok(None);
        };
        let row: Option<(String, String)> =
            localwayback_core::db::query_as("SELECT ciphertext, nonce FROM secrets WHERE name = ?")
                .bind(reference)
                .fetch_optional(&self.pool)
                .await?;
        match row {
            Some((ciphertext, nonce)) if nonce == "plain" => Ok(Some(ciphertext)),
            Some(_) => {
                warn!(
                    source = %source.name,
                    "git token secret is encrypted; set GIT_TOKEN for now"
                );
                Ok(None)
            }
            None => Ok(None),
        }
    }
}

fn attachment_id_path(id: &str) -> String {
    format!("/attachments/{id}")
}

/// Derive the wiki clone URL from the repository URL. Works for HTTPS, scp-like
/// and local fixture paths; the git policy re-checks the result before cloning.
pub fn wiki_upstream_url(upstream: &str) -> String {
    let trimmed = upstream.trim_end_matches('/');
    let base = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    format!("{base}.wiki.git")
}

fn attachment_urls(body: &str, api_base: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for (index, _) in body.char_indices() {
        let tail = &body[index..];
        if !(tail.starts_with("https://") || tail.starts_with("http://")) {
            continue;
        }
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\'' | '<'))
            .unwrap_or(tail.len());
        let url = &tail[..end];
        if is_attachment_url(url, api_base) && !urls.iter().any(|existing| existing == url) {
            urls.push(url.to_string());
        }
    }
    urls
}

/// Issue bodies are written by strangers. Only fetch from GitHub's own
/// attachment hosts (or the configured provider), never from a host that merely
/// contains `githubusercontent.com` in its path or query.
fn is_attachment_url(url: &str, api_base: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    let is_attachment_path = path.starts_with("/user-attachments/assets/")
        || path.starts_with("/user-attachments/files/");

    if let Ok(provider) = reqwest::Url::parse(api_base)
        && provider.host_str().map(str::to_ascii_lowercase).as_deref() == Some(host.as_str())
        && provider.port_or_known_default() == parsed.port_or_known_default()
    {
        return is_attachment_path;
    }
    if parsed.scheme() != "https" || parsed.port().is_some() || !parsed.username().is_empty() {
        return false;
    }
    (host == "github.com" && is_attachment_path)
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

fn attachment_filename(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let candidate = path.rsplit('/').next().unwrap_or("attachment");
    let cleaned: String = candidate
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '/' && *ch != '\\')
        .collect();
    if cleaned.is_empty() {
        "attachment".to_string()
    } else {
        cleaned
    }
}

const KNOWN_FORGES: &[&str] = &[
    "github.com",
    "www.github.com",
    "gitlab.com",
    "www.gitlab.com",
    "codeberg.org",
    "bitbucket.org",
];

/// First path segments on the known forges that are site pages, not owners.
const RESERVED_OWNERS: &[&str] = &[
    "about",
    "account",
    "apps",
    "collections",
    "dashboard",
    "enterprise",
    "events",
    "explore",
    "features",
    "groups",
    "issues",
    "join",
    "login",
    "marketplace",
    "new",
    "notifications",
    "org",
    "orgs",
    "pricing",
    "pulls",
    "repo",
    "search",
    "security",
    "settings",
    "site",
    "sponsors",
    "topics",
    "trending",
    "user",
    "users",
    "workspace",
];

/// Whether a pasted web URL names a repository itself, so a mirror can be
/// offered without guessing. Deliberately strict: http(s) only, no
/// credentials, query or fragment, and exactly `owner/repo` after dropping a
/// `.git` suffix. A known forge (GitHub, GitLab, Codeberg, Bitbucket) needs no
/// suffix; any other host needs `.git`. Issue, pull, tree and blob pages on a
/// forge, and site pages such as `github.com/orgs/x`, are not repositories.
pub fn looks_like_git_repo_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let Some(segments) = parsed.path_segments() else {
        return false;
    };
    let mut segments: Vec<&str> = segments.filter(|segment| !segment.is_empty()).collect();
    if segments.len() != 2 {
        return false;
    }
    let has_suffix = segments[1].ends_with(".git");
    if has_suffix {
        segments[1] = &segments[1][..segments[1].len() - ".git".len()];
    }
    if segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    if KNOWN_FORGES.contains(&host.as_str()) {
        let owner = segments[0].to_ascii_lowercase();
        return !RESERVED_OWNERS.contains(&owner.as_str());
    }
    has_suffix
}

/// Parse `https://github.com/owner/repo(.git)` and `git@github.com:owner/repo.git`
/// under the default policy (no local paths, no options, no helpers).
pub fn parse_repo_url(url: &str) -> Option<(String, String)> {
    parse_repo_url_with(url, &GitPolicy::default())
}

/// Parse an upstream URL, returning `None` for anything the policy refuses.
/// With `allow_local`, plain filesystem paths ending in `owner/repo` parse too.
pub fn parse_repo_url_with(url: &str, policy: &GitPolicy) -> Option<(String, String)> {
    policy.check_url(url).ok()?;
    let trimmed = url.trim().trim_end_matches('/');
    let path = if let Some(rest) = trimmed.split_once("://").map(|(_, rest)| rest) {
        rest.split_once('/').map(|(_, path)| path)?
    } else if let Some((_, path)) = trimmed.split_once(':')
        && !trimmed.starts_with('/')
        && !trimmed.starts_with('.')
    {
        path
    } else {
        trimmed
    };
    let mut segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    let name = segments.pop()?.trim_end_matches(".git");
    let owner = segments.pop()?;
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some((owner.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::looks_like_git_repo_url;

    #[test]
    fn known_forges_need_exactly_owner_and_repo() {
        for url in [
            "https://github.com/octocat/Hello-World",
            "https://github.com/octocat/Hello-World/",
            "https://github.com/octocat/Hello-World.git",
            "http://www.github.com/octocat/Hello-World",
            "https://gitlab.com/group/project",
            "https://www.gitlab.com/group/project.git",
            "https://codeberg.org/forgejo/forgejo",
            "https://bitbucket.org/atlassian/python-bitbucket",
            "  https://GitHub.com/octocat/Hello-World  ",
        ] {
            assert!(looks_like_git_repo_url(url), "{url}");
        }
    }

    #[test]
    fn dot_git_marks_a_repository_on_any_host() {
        assert!(looks_like_git_repo_url("https://example.com/a/b.git"));
        assert!(looks_like_git_repo_url("http://93.184.216.34/a/b.git"));
        assert!(!looks_like_git_repo_url("https://example.com/a/b/c.git"));
        assert!(!looks_like_git_repo_url("https://example.com/b.git"));
        assert!(!looks_like_git_repo_url("https://example.com/a/.git"));
    }

    #[test]
    fn ordinary_pages_and_forge_subpages_are_not_repositories() {
        for url in [
            "https://example.com/a/b",
            "https://example.com/",
            "https://github.com/octocat",
            "https://github.com/octocat/Hello-World/issues/1",
            "https://github.com/octocat/Hello-World/pull/2",
            "https://github.com/octocat/Hello-World/tree/main",
            "https://github.com/octocat/Hello-World/blob/main/README",
            "https://github.com/octocat/Hello-World?tab=readme",
            "https://github.com/octocat/Hello-World#readme",
            "https://github.com/orgs/octocat",
            "https://github.com/topics/rust",
            "https://user:pw@github.com/octocat/Hello-World",
            "https://github.com/octocat/.git",
        ] {
            assert!(!looks_like_git_repo_url(url), "{url}");
        }
    }

    #[test]
    fn non_http_and_unparseable_urls_are_refused() {
        for url in [
            "",
            "github.com/octocat/Hello-World",
            "git@github.com:octocat/Hello-World.git",
            "ssh://git@github.com/octocat/Hello-World.git",
            "git://github.com/octocat/Hello-World.git",
            "file:///srv/git/a/b.git",
            "ftp://example.com/a/b.git",
            "not a url",
        ] {
            assert!(!looks_like_git_repo_url(url), "{url}");
        }
    }
}
