//! SQLite persistence for git sources, repositories, snapshots and threads.

use localwayback_core::ids::{new_id, now_ms};
use sqlx::AnyPool;

use crate::error::{GitError, Result};
use crate::model::{
    GitAttachmentRecord, GitRepoRecord, GitSnapshotRecord, GitSourceRecord, GitSyncState,
    GitThreadEventRecord, GitThreadRecord, ParsedThread,
};

const REPO_COLUMNS: &str = "r.id, r.source_id, s.name AS source_name, s.kind AS source_kind,
    r.owner, r.name, r.default_branch, r.upstream_url, r.mirrored_bare_key,
    r.last_fetch_at, r.last_commit_sha, r.etag, r.stars, r.forks, r.license,
    r.description, r.archived, r.visibility, r.deleted_upstream,
    r.consecutive_failures, r.last_error, r.created_at, r.updated_at";

pub async fn create_source(pool: &AnyPool, name: &str, base_url: Option<&str>) -> Result<String> {
    if let Some(existing) = source_by_name(pool, name).await? {
        return Ok(existing.id);
    }
    let id = new_id();
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO git_sources
             (id, name, kind, base_url, include_json, options_json, enabled, created_at, updated_at)
         VALUES (?, ?, 'generic_git', ?, '{}', ?, 1, ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(base_url)
    .bind(default_options_json())
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

fn default_options_json() -> &'static str {
    r#"{"include_issues":true,"include_prs":true,"include_wiki":false,"include_releases":false,"include_discussions":false,"mirror_refs":true}"#
}

pub async fn source_by_name(pool: &AnyPool, name: &str) -> Result<Option<GitSourceRecord>> {
    let row = localwayback_core::db::query_as::<GitSourceRecord>(
        "SELECT id, name, kind, base_url, token_secret_ref, include_json, options_json,
                enabled, created_at, updated_at
         FROM git_sources WHERE name = ?",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_source(pool: &AnyPool, id: &str) -> Result<Option<GitSourceRecord>> {
    let row = localwayback_core::db::query_as::<GitSourceRecord>(
        "SELECT id, name, kind, base_url, token_secret_ref, include_json, options_json,
                enabled, created_at, updated_at
         FROM git_sources WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn create_repo(
    pool: &AnyPool,
    source_id: &str,
    owner: &str,
    name: &str,
    upstream_url: &str,
    bare_key: &str,
) -> Result<String> {
    if let Some(existing) = repo_by_path(pool, source_id, owner, name).await? {
        return Ok(existing.id);
    }
    let id = new_id();
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO git_repos
             (id, source_id, owner, name, upstream_url, mirrored_bare_key,
              created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(source_id)
    .bind(owner)
    .bind(name)
    .bind(upstream_url)
    .bind(bare_key)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn get_repo(pool: &AnyPool, id: &str) -> Result<Option<GitRepoRecord>> {
    let sql = format!(
        "SELECT {REPO_COLUMNS} FROM git_repos r
         JOIN git_sources s ON s.id = r.source_id WHERE r.id = ?"
    );
    let row = localwayback_core::db::query_as::<GitRepoRecord>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn repo_by_path(
    pool: &AnyPool,
    source_id: &str,
    owner: &str,
    name: &str,
) -> Result<Option<GitRepoRecord>> {
    let sql = format!(
        "SELECT {REPO_COLUMNS} FROM git_repos r
         JOIN git_sources s ON s.id = r.source_id
         WHERE r.source_id = ? AND r.owner = ? AND r.name = ?"
    );
    let row = localwayback_core::db::query_as::<GitRepoRecord>(&sql)
        .bind(source_id)
        .bind(owner)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Resolve a repo by source name plus owner/name, or by bare repo id.
pub async fn resolve_repo(
    pool: &AnyPool,
    source: Option<&str>,
    owner: Option<&str>,
    name: Option<&str>,
    id: Option<&str>,
) -> Result<Option<GitRepoRecord>> {
    if let Some(id) = id {
        return get_repo(pool, id).await;
    }
    let (Some(source), Some(owner), Some(name)) = (source, owner, name) else {
        return Ok(None);
    };
    let Some(source) = source_by_name(pool, source).await? else {
        return Ok(None);
    };
    repo_by_path(pool, &source.id, owner, name).await
}

pub async fn list_repos(pool: &AnyPool) -> Result<Vec<GitRepoRecord>> {
    let sql = format!(
        "SELECT {REPO_COLUMNS} FROM git_repos r
         JOIN git_sources s ON s.id = r.source_id
         ORDER BY s.name, r.owner, r.name"
    );
    let rows = localwayback_core::db::query_as::<GitRepoRecord>(&sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn latest_snapshot(pool: &AnyPool, repo_id: &str) -> Result<Option<GitSnapshotRecord>> {
    let row = localwayback_core::db::query_as::<GitSnapshotRecord>(
        "SELECT id, repo_id, taken_at, head_sha, refs_json, pack_blob_hashes_json,
                bundle_blob_hash, size_bytes, rewritten_history
         FROM git_repo_snapshots
         WHERE repo_id = ? ORDER BY taken_at DESC LIMIT 1",
    )
    .bind(repo_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn snapshots(pool: &AnyPool, repo_id: &str) -> Result<Vec<GitSnapshotRecord>> {
    let rows = localwayback_core::db::query_as::<GitSnapshotRecord>(
        "SELECT id, repo_id, taken_at, head_sha, refs_json, pack_blob_hashes_json,
                bundle_blob_hash, size_bytes, rewritten_history
         FROM git_repo_snapshots
         WHERE repo_id = ? ORDER BY taken_at DESC",
    )
    .bind(repo_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn snapshot_at_head(
    pool: &AnyPool,
    repo_id: &str,
    head_sha: &str,
) -> Result<Option<GitSnapshotRecord>> {
    let row = localwayback_core::db::query_as::<GitSnapshotRecord>(
        "SELECT id, repo_id, taken_at, head_sha, refs_json, pack_blob_hashes_json,
                bundle_blob_hash, size_bytes, rewritten_history
         FROM git_repo_snapshots WHERE repo_id = ? AND head_sha = ?",
    )
    .bind(repo_id)
    .bind(head_sha)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_snapshot(
    pool: &AnyPool,
    repo_id: &str,
    head_sha: &str,
    refs_json: &str,
    bundle_blob_hash: Option<&str>,
    size_bytes: i64,
    rewritten_history: bool,
) -> Result<String> {
    let id = new_id();
    localwayback_core::db::query(
        "INSERT INTO git_repo_snapshots
             (id, repo_id, taken_at, head_sha, refs_json, pack_blob_hashes_json,
              bundle_blob_hash, size_bytes, rewritten_history)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(repo_id)
    .bind(now_ms())
    .bind(head_sha)
    .bind(refs_json)
    .bind(serde_json::json!(bundle_blob_hash.map(|h| vec![h])).to_string())
    .bind(bundle_blob_hash)
    .bind(size_bytes)
    .bind(i64::from(rewritten_history))
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn update_repo_after_sync(
    pool: &AnyPool,
    repo_id: &str,
    head_sha: Option<&str>,
    default_branch: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE git_repos SET
             last_fetch_at = ?, last_commit_sha = COALESCE(?, last_commit_sha),
             default_branch = COALESCE(?, default_branch),
             consecutive_failures = 0, last_error = NULL, updated_at = ?
         WHERE id = ?",
    )
    .bind(now_ms())
    .bind(head_sha)
    .bind(default_branch)
    .bind(now_ms())
    .bind(repo_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_failure(pool: &AnyPool, repo_id: &str, error: &str) -> Result<()> {
    localwayback_core::db::query(
        "UPDATE git_repos SET consecutive_failures = consecutive_failures + 1,
             last_error = ?, updated_at = ? WHERE id = ?",
    )
    .bind(error)
    .bind(now_ms())
    .bind(repo_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn sync_state(pool: &AnyPool, repo_id: &str, kind: &str) -> Result<GitSyncState> {
    let row = localwayback_core::db::query_as::<GitSyncState>(
        "SELECT etag, last_synced_at, cursor, last_status, last_error, rate_limit_json
         FROM git_sync_state WHERE repo_id = ? AND kind = ?",
    )
    .bind(repo_id)
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or_default())
}

#[allow(clippy::too_many_arguments)]
pub async fn put_sync_state(
    pool: &AnyPool,
    repo_id: &str,
    kind: &str,
    etag: Option<&str>,
    last_synced_at: Option<i64>,
    cursor: Option<&str>,
    status: &str,
    error: Option<&str>,
    rate_limit_json: Option<&str>,
) -> Result<()> {
    localwayback_core::db::query(
        "INSERT INTO git_sync_state
             (repo_id, kind, etag, last_synced_at, cursor, last_status, last_error, rate_limit_json)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (repo_id, kind) DO UPDATE SET
             etag = excluded.etag,
             last_synced_at = COALESCE(excluded.last_synced_at, git_sync_state.last_synced_at),
             cursor = excluded.cursor,
             last_status = excluded.last_status,
             last_error = excluded.last_error,
             rate_limit_json = COALESCE(excluded.rate_limit_json, git_sync_state.rate_limit_json)",
    )
    .bind(repo_id)
    .bind(kind)
    .bind(etag)
    .bind(last_synced_at)
    .bind(cursor)
    .bind(status)
    .bind(error)
    .bind(rate_limit_json)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn upsert_thread(
    pool: &AnyPool,
    repo_id: &str,
    parsed: &ParsedThread,
    body_md: Option<&str>,
    snapshot_at: i64,
) -> Result<(String, bool)> {
    let labels_json = serde_json::to_string(&parsed.labels)
        .map_err(|err| GitError::Provider(format!("labels: {err}")))?;
    let raw_json = parsed.raw.to_string();
    let existing: Option<String> = localwayback_core::db::query_scalar(
        "SELECT id FROM git_threads WHERE repo_id = ? AND kind = ? AND number = ?",
    )
    .bind(repo_id)
    .bind(&parsed.kind)
    .bind(parsed.number)
    .fetch_optional(pool)
    .await?;

    if let Some(id) = existing {
        localwayback_core::db::query(
            "UPDATE git_threads SET
                 external_id = ?, title = ?, body_md = ?, state = ?, author = ?,
                 labels_json = ?, milestone = ?, created_at_upstream = ?,
                 updated_at_upstream = ?, closed_at_upstream = ?, snapshot_at = ?,
                 raw_json = ?, vanished_upstream = 0, deleted_upstream = 0,
                 comment_count = ?, last_synced_at = ?
             WHERE id = ?",
        )
        .bind(&parsed.external_id)
        .bind(&parsed.title)
        .bind(body_md)
        .bind(&parsed.state)
        .bind(&parsed.author)
        .bind(&labels_json)
        .bind(&parsed.milestone)
        .bind(parsed.created_at)
        .bind(parsed.updated_at)
        .bind(parsed.closed_at)
        .bind(snapshot_at)
        .bind(&raw_json)
        .bind(parsed.comment_count)
        .bind(snapshot_at)
        .bind(&id)
        .execute(pool)
        .await?;
        Ok((id, false))
    } else {
        let id = new_id();
        localwayback_core::db::query(
            "INSERT INTO git_threads
                 (id, repo_id, kind, number, external_id, title, body_md, state, author,
                  labels_json, milestone, created_at_upstream, updated_at_upstream,
                  closed_at_upstream, snapshot_at, raw_json, vanished_upstream,
                  deleted_upstream, comment_count, last_synced_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, ?, ?)",
        )
        .bind(&id)
        .bind(repo_id)
        .bind(&parsed.kind)
        .bind(parsed.number)
        .bind(&parsed.external_id)
        .bind(&parsed.title)
        .bind(body_md)
        .bind(&parsed.state)
        .bind(&parsed.author)
        .bind(&labels_json)
        .bind(&parsed.milestone)
        .bind(parsed.created_at)
        .bind(parsed.updated_at)
        .bind(parsed.closed_at)
        .bind(snapshot_at)
        .bind(&raw_json)
        .bind(parsed.comment_count)
        .bind(snapshot_at)
        .execute(pool)
        .await?;
        Ok((id, true))
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_event(
    pool: &AnyPool,
    thread_id: &str,
    kind: &str,
    source_key: &str,
    author: Option<&str>,
    body_md: Option<&str>,
    meta_json: Option<&str>,
    created_at_upstream: Option<i64>,
    snapshot_at: i64,
    ordinal: i64,
) -> Result<String> {
    let id: String = localwayback_core::db::query_scalar(
        "INSERT INTO git_thread_events
             (id, thread_id, kind, source_key, author, body_md, meta_json,
              created_at_upstream, snapshot_at, ordinal)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (thread_id, source_key) DO UPDATE SET
             kind = excluded.kind,
             author = excluded.author,
             body_md = excluded.body_md,
             meta_json = excluded.meta_json,
             created_at_upstream = excluded.created_at_upstream,
             snapshot_at = excluded.snapshot_at,
             ordinal = excluded.ordinal
         RETURNING id",
    )
    .bind(new_id())
    .bind(thread_id)
    .bind(kind)
    .bind(source_key)
    .bind(author)
    .bind(body_md)
    .bind(meta_json)
    .bind(created_at_upstream)
    .bind(snapshot_at)
    .bind(ordinal)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_attachment(
    pool: &AnyPool,
    thread_id: &str,
    event_id: Option<&str>,
    filename: &str,
    blob_hash: Option<&str>,
    original_url: &str,
    size_bytes: Option<i64>,
    status: &str,
    skip_reason: Option<&str>,
) -> Result<String> {
    let id: String = localwayback_core::db::query_scalar(
        "INSERT INTO git_thread_attachments
             (id, thread_id, event_id, filename, blob_hash, original_url,
              size_bytes, status, skip_reason, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (thread_id, original_url) DO UPDATE SET
             event_id = excluded.event_id,
             filename = excluded.filename,
             blob_hash = excluded.blob_hash,
             size_bytes = excluded.size_bytes,
             status = excluded.status,
             skip_reason = excluded.skip_reason
         RETURNING id",
    )
    .bind(new_id())
    .bind(thread_id)
    .bind(event_id)
    .bind(filename)
    .bind(blob_hash)
    .bind(original_url)
    .bind(size_bytes)
    .bind(status)
    .bind(skip_reason)
    .bind(now_ms())
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn thread_by_number(
    pool: &AnyPool,
    repo_id: &str,
    kind: &str,
    number: i64,
) -> Result<Option<GitThreadRecord>> {
    let row = localwayback_core::db::query_as::<GitThreadRecord>(
        "SELECT id, repo_id, kind, number, external_id, title, body_md,
                body_html_snapshot, state, author, labels_json, milestone,
                created_at_upstream, updated_at_upstream, closed_at_upstream,
                snapshot_at, raw_json, vanished_upstream, deleted_upstream,
                comment_count, last_synced_at, etag
         FROM git_threads WHERE repo_id = ? AND kind = ? AND number = ?",
    )
    .bind(repo_id)
    .bind(kind)
    .bind(number)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn wiki_page_by_slug(
    pool: &AnyPool,
    repo_id: &str,
    slug: &str,
) -> Result<Option<GitThreadRecord>> {
    let row = localwayback_core::db::query_as::<GitThreadRecord>(
        "SELECT id, repo_id, kind, number, external_id, title, body_md,
                body_html_snapshot, state, author, labels_json, milestone,
                created_at_upstream, updated_at_upstream, closed_at_upstream,
                snapshot_at, raw_json, vanished_upstream, deleted_upstream,
                comment_count, last_synced_at, etag
         FROM git_threads
         WHERE repo_id = ? AND kind = 'wiki_page' AND external_id = ?",
    )
    .bind(repo_id)
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn threads(pool: &AnyPool, repo_id: &str, kind: &str) -> Result<Vec<GitThreadRecord>> {
    let rows = localwayback_core::db::query_as::<GitThreadRecord>(
        "SELECT id, repo_id, kind, number, external_id, title, body_md,
                body_html_snapshot, state, author, labels_json, milestone,
                created_at_upstream, updated_at_upstream, closed_at_upstream,
                snapshot_at, raw_json, vanished_upstream, deleted_upstream,
                comment_count, last_synced_at, etag
         FROM git_threads WHERE repo_id = ? AND kind = ?
         ORDER BY updated_at_upstream DESC, number DESC",
    )
    .bind(repo_id)
    .bind(kind)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn all_threads(pool: &AnyPool, repo_id: &str) -> Result<Vec<GitThreadRecord>> {
    let rows = localwayback_core::db::query_as::<GitThreadRecord>(
        "SELECT id, repo_id, kind, number, external_id, title, body_md,
                body_html_snapshot, state, author, labels_json, milestone,
                created_at_upstream, updated_at_upstream, closed_at_upstream,
                snapshot_at, raw_json, vanished_upstream, deleted_upstream,
                comment_count, last_synced_at, etag
         FROM git_threads WHERE repo_id = ?
         ORDER BY updated_at_upstream DESC, number DESC",
    )
    .bind(repo_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn thread_events(pool: &AnyPool, thread_id: &str) -> Result<Vec<GitThreadEventRecord>> {
    let rows = localwayback_core::db::query_as::<GitThreadEventRecord>(
        "SELECT id, thread_id, kind, source_key, author, body_md,
                body_html_snapshot, meta_json, created_at_upstream, snapshot_at, ordinal
         FROM git_thread_events WHERE thread_id = ? ORDER BY ordinal, created_at_upstream",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn thread_attachments(
    pool: &AnyPool,
    thread_id: &str,
) -> Result<Vec<GitAttachmentRecord>> {
    let rows = localwayback_core::db::query_as::<GitAttachmentRecord>(
        "SELECT id, thread_id, event_id, filename, blob_hash, original_url,
                size_bytes, status, skip_reason, created_at
         FROM git_thread_attachments WHERE thread_id = ? ORDER BY created_at",
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn attachment_by_id(pool: &AnyPool, id: &str) -> Result<Option<GitAttachmentRecord>> {
    let row = localwayback_core::db::query_as::<GitAttachmentRecord>(
        "SELECT id, thread_id, event_id, filename, blob_hash, original_url,
                size_bytes, status, skip_reason, created_at
         FROM git_thread_attachments WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn attachment_for_url(
    pool: &AnyPool,
    thread_id: &str,
    original_url: &str,
) -> Result<Option<GitAttachmentRecord>> {
    let row = localwayback_core::db::query_as::<GitAttachmentRecord>(
        "SELECT id, thread_id, event_id, filename, blob_hash, original_url,
                size_bytes, status, skip_reason, created_at
         FROM git_thread_attachments WHERE thread_id = ? AND original_url = ?",
    )
    .bind(thread_id)
    .bind(original_url)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn attachment_in_repo(pool: &AnyPool, id: &str, repo_id: &str) -> Result<bool> {
    let found: Option<i64> = localwayback_core::db::query_scalar(
        "SELECT 1 FROM git_thread_attachments a
         JOIN git_threads t ON t.id = a.thread_id
         WHERE a.id = ? AND t.repo_id = ?",
    )
    .bind(id)
    .bind(repo_id)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

pub async fn count_threads(pool: &AnyPool, repo_id: &str, kind: &str) -> Result<i64> {
    let count: i64 = localwayback_core::db::query_scalar(
        "SELECT COUNT(*) FROM git_threads WHERE repo_id = ? AND kind = ?",
    )
    .bind(repo_id)
    .bind(kind)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn mark_vanished(pool: &AnyPool, thread_id: &str) -> Result<()> {
    localwayback_core::db::query("UPDATE git_threads SET vanished_upstream = 1 WHERE id = ?")
        .bind(thread_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn clear_vanished(pool: &AnyPool, thread_id: &str) -> Result<()> {
    localwayback_core::db::query("UPDATE git_threads SET vanished_upstream = 0 WHERE id = ?")
        .bind(thread_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Latest `git_repo_sync` job state per repository id, newest job first.
///
/// The UI needs to tell "never registered a mirror" apart from "the clone is
/// still running". Rows whose payload cannot be parsed are ignored.
pub async fn latest_sync_states(
    pool: &AnyPool,
) -> Result<std::collections::HashMap<String, (String, Option<String>)>> {
    use sqlx::Row;

    let rows = localwayback_core::db::query(
        "SELECT payload_json, status, last_error FROM jobs
         WHERE kind = ? ORDER BY created_at DESC",
    )
    .bind(crate::jobs::GIT_REPO_SYNC)
    .fetch_all(pool)
    .await?;
    let mut states = std::collections::HashMap::new();
    for row in rows {
        let payload: String = row.try_get("payload_json")?;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        let Some(repo_id) = value.get("repo_id").and_then(|value| value.as_str()) else {
            continue;
        };
        let status: String = row.try_get("status")?;
        let error: Option<String> = row.try_get("last_error")?;
        states.entry(repo_id.to_string()).or_insert((status, error));
    }
    Ok(states)
}
