//! `GET /api/v1/openapi.json`: a static, honest list of the HTTP surface.
//!
//! Only paths, methods, a one-line summary and the access each needs
//! (`x-access`) are listed. Request and response schemas are deliberately not
//! invented: the handlers define them, and a wrong schema is worse than none.
//! A unit test fails when a route literal in the routers is missing here.

use axum::Json;
use serde_json::{Map, Value, json};

/// `(path, method, access, summary)`.
const OPERATIONS: &[(&str, &str, &str, &str)] = &[
    ("/api/v1/openapi.json", "get", "read", "This document"),
    (
        "/api/v1/auth/login",
        "post",
        "public",
        "Sign in; returns a CSRF token",
    ),
    ("/api/v1/auth/logout", "post", "auth", "Sign out"),
    ("/api/v1/auth/me", "get", "auth", "The calling principal"),
    ("/api/v1/items", "get", "read", "List items (cursor paged)"),
    (
        "/api/v1/items",
        "post",
        "write",
        "Direct multipart upload (small files)",
    ),
    (
        "/api/v1/items/{id}",
        "get",
        "read",
        "One item with tags and collections",
    ),
    (
        "/api/v1/items/{id}",
        "patch",
        "write",
        "Edit title, description, visibility (uploader of the item, curator or admin)",
    ),
    (
        "/api/v1/items/{id}",
        "delete",
        "write",
        "Soft-delete (uploader of the item, curator or admin)",
    ),
    (
        "/api/v1/items/{id}/raw",
        "get",
        "read",
        "Stored bytes (also HEAD, Range)",
    ),
    (
        "/api/v1/items/{id}/download",
        "get",
        "read",
        "Stored bytes as an attachment (also HEAD, Range)",
    ),
    (
        "/api/v1/items/{id}/preview/{kind}",
        "get",
        "read",
        "Cached derivative",
    ),
    (
        "/api/v1/captures/{id}/thumb",
        "get",
        "read",
        "Cached thumbnail for an archived web capture",
    ),
    ("/api/v1/items/{id}/pin", "post", "curate", "Pin"),
    ("/api/v1/items/{id}/unpin", "post", "curate", "Unpin"),
    ("/api/v1/items/{id}/tags", "get", "read", "Tags of an item"),
    ("/api/v1/items/{id}/tags", "post", "curate", "Attach a tag"),
    (
        "/api/v1/items/{id}/tags/{tag}",
        "delete",
        "curate",
        "Detach a tag",
    ),
    (
        "/api/v1/items/{id}/collections",
        "get",
        "read",
        "Collections of an item",
    ),
    (
        "/api/v1/items/{id}/collections",
        "post",
        "curate",
        "Add to a collection",
    ),
    (
        "/api/v1/items/{id}/collections/{collection_id}",
        "delete",
        "curate",
        "Remove from a collection",
    ),
    ("/api/v1/collections", "get", "read", "List collections"),
    (
        "/api/v1/collections",
        "post",
        "write",
        "Create a collection",
    ),
    ("/api/v1/collections/{id}", "get", "read", "One collection"),
    (
        "/api/v1/collections/{id}",
        "patch",
        "curate",
        "Edit a collection",
    ),
    (
        "/api/v1/collections/{id}",
        "delete",
        "curate",
        "Delete a collection",
    ),
    ("/api/v1/tags", "get", "read", "Tags with counts"),
    (
        "/api/v1/search",
        "get",
        "read",
        "Full-text search with filters",
    ),
    (
        "/api/v1/saved-searches",
        "get",
        "auth",
        "Your saved searches",
    ),
    (
        "/api/v1/saved-searches",
        "post",
        "auth",
        "Create a saved search",
    ),
    (
        "/api/v1/saved-searches/{id}",
        "patch",
        "auth",
        "Edit a saved search",
    ),
    (
        "/api/v1/saved-searches/{id}",
        "delete",
        "auth",
        "Delete a saved search",
    ),
    (
        "/api/v1/saved-searches/{id}/feed-token",
        "post",
        "auth",
        "Mint a feed token (shown once, rotates the old one)",
    ),
    (
        "/api/v1/saved-searches/{id}/feed-token",
        "delete",
        "auth",
        "Revoke the feed token",
    ),
    (
        "/feeds/search/{file}",
        "get",
        "public",
        "RSS or Atom feed addressed by its secret token",
    ),
    (
        "/oai",
        "get",
        "read",
        "OAI-PMH 2.0 (public, listed items only)",
    ),
    (
        "/api/v1/uploads",
        "post",
        "write",
        "Start a resumable upload",
    ),
    (
        "/api/v1/uploads/{id}",
        "get",
        "write",
        "Upload status (owner or admin)",
    ),
    (
        "/api/v1/uploads/{id}",
        "patch",
        "write",
        "Append a chunk (Content-Range)",
    ),
    ("/api/v1/uploads/{id}", "delete", "write", "Abort an upload"),
    (
        "/api/v1/uploads/{id}/complete",
        "post",
        "write",
        "Finish an upload",
    ),
    (
        "/api/v1/uploads/{id}/warc",
        "post",
        "write",
        "Queue WARC indexing for a completed upload",
    ),
    (
        "/api/v1/uploads/{id}/warc",
        "get",
        "write",
        "WARC indexing job status and result (owner or admin)",
    ),
    ("/api/v1/exports", "get", "read", "List exports"),
    (
        "/api/v1/exports",
        "post",
        "read",
        "Create an export (public-visible items only)",
    ),
    ("/api/v1/exports/{id}", "get", "read", "One export"),
    (
        "/api/v1/exports/{id}/download",
        "get",
        "read",
        "Download an export artifact",
    ),
    (
        "/api/v1/torrents",
        "get",
        "read",
        "Torrent metadata (disabled unless opted in)",
    ),
    (
        "/api/v1/torrents",
        "post",
        "write",
        "Upload a .torrent file",
    ),
    (
        "/api/v1/torrents/magnet",
        "post",
        "write",
        "Add a magnet link",
    ),
    (
        "/api/v1/torrents/ia",
        "post",
        "write",
        "Add torrents of an Internet Archive item",
    ),
    ("/api/v1/torrents/{infohash}", "get", "read", "One torrent"),
    (
        "/api/v1/torrents/{infohash}/policy",
        "patch",
        "write",
        "Set the download policy",
    ),
    (
        "/api/v1/torrents/{infohash}/torrent",
        "get",
        "read",
        "The stored .torrent file",
    ),
    ("/api/v1/admin/dht", "get", "admin", "DHT summary"),
    (
        "/api/v1/admin/dht/blocklist",
        "get",
        "admin",
        "DHT hash blocklist",
    ),
    (
        "/api/v1/admin/dht/blocklist",
        "post",
        "admin",
        "Import blocklist hashes",
    ),
    (
        "/api/v1/admin/dht/blocklist/{hash}",
        "delete",
        "admin",
        "Remove a blocklisted hash",
    ),
    ("/api/v1/admin/jobs", "get", "admin", "Job queue"),
    ("/api/v1/admin/jobs/{id}", "get", "admin", "One job"),
    (
        "/api/v1/admin/jobs/{id}/retry",
        "post",
        "admin",
        "Retry a job",
    ),
    (
        "/api/v1/admin/jobs/{id}/cancel",
        "post",
        "admin",
        "Cancel a job",
    ),
    (
        "/api/v1/admin/jobs/kinds/{kind}/pause",
        "post",
        "admin",
        "Pause a job kind",
    ),
    (
        "/api/v1/admin/jobs/kinds/{kind}/resume",
        "post",
        "admin",
        "Resume a job kind",
    ),
    (
        "/api/v1/admin/blocked-blobs",
        "get",
        "admin",
        "Hashes blocked by a takedown",
    ),
    (
        "/api/v1/admin/blocked-blobs/{hash}",
        "delete",
        "admin",
        "Unblock a hash",
    ),
    (
        "/api/v1/admin/at-risk",
        "get",
        "admin",
        "At-risk format report",
    ),
    (
        "/api/v1/admin/notifications",
        "get",
        "admin",
        "Operator notifications",
    ),
    (
        "/api/v1/admin/notifications",
        "post",
        "admin",
        "Mark notifications read",
    ),
    (
        "/api/v1/admin/notifications/test",
        "post",
        "admin",
        "Send a test webhook",
    ),
    (
        "/api/v1/admin/integrity/summary",
        "get",
        "admin",
        "Replica health summary",
    ),
    (
        "/api/v1/admin/integrity/quarantine",
        "get",
        "admin",
        "Quarantine list",
    ),
    (
        "/api/v1/admin/integrity/trash",
        "get",
        "admin",
        "Trash list",
    ),
    (
        "/api/v1/admin/integrity/scrub",
        "post",
        "admin",
        "Run a scrub",
    ),
    (
        "/api/v1/admin/integrity/doctor",
        "post",
        "admin",
        "Run the doctor",
    ),
    (
        "/api/v1/admin/integrity/quarantine/{id}/adopt",
        "post",
        "admin",
        "Adopt a quarantined object",
    ),
    (
        "/api/v1/admin/integrity/quarantine/{id}/purge",
        "post",
        "admin",
        "Purge a quarantined object",
    ),
    ("/api/v1/admin/parity", "get", "admin", "Parity sets"),
    (
        "/api/v1/admin/parity",
        "post",
        "admin",
        "Create a parity set (parity.enabled)",
    ),
    (
        "/api/v1/admin/parity/{id}",
        "delete",
        "admin",
        "Delete a parity set (parity only)",
    ),
    (
        "/api/v1/admin/parity/{id}/verify",
        "post",
        "admin",
        "Verify a parity set",
    ),
    (
        "/api/v1/admin/parity/{id}/repair",
        "post",
        "admin",
        "Repair from parity",
    ),
    (
        "/api/v1/admin/blobs/{hash}",
        "get",
        "admin",
        "Blob inspector",
    ),
    (
        "/api/v1/admin/blobs/{hash}/verify",
        "post",
        "admin",
        "Verify a blob",
    ),
    ("/api/v1/admin/storage", "get", "admin", "Storage tiers"),
    ("/api/v1/admin/audit", "get", "admin", "Audit log"),
    ("/api/v1/admin/users", "get", "admin", "Users"),
    ("/api/v1/admin/users", "post", "admin", "Create a user"),
    ("/api/v1/admin/users/{id}", "get", "admin", "One user"),
    (
        "/api/v1/admin/users/{id}",
        "patch",
        "admin",
        "Change role, quota or disabled",
    ),
    (
        "/api/v1/admin/users/{id}",
        "delete",
        "admin",
        "Soft-delete a user",
    ),
    (
        "/api/v1/admin/users/{id}/tokens",
        "get",
        "admin",
        "A user's API tokens (no secrets)",
    ),
    (
        "/api/v1/admin/users/{id}/tokens",
        "post",
        "admin",
        "Create a token (secret shown once)",
    ),
    (
        "/api/v1/admin/users/{id}/tokens/{token_id}",
        "delete",
        "admin",
        "Revoke a token",
    ),
    (
        "/api/v1/admin/users/{id}/logout",
        "post",
        "admin",
        "Force logout",
    ),
    (
        "/api/v1/admin/collections/{slug}/visibility",
        "patch",
        "admin",
        "Set collection visibility",
    ),
    ("/api/v1/admin/stats", "get", "admin", "Instance statistics"),
    (
        "/api/v1/admin/config",
        "get",
        "admin",
        "Loaded configuration, secrets redacted",
    ),
    (
        "/api/v1/admin/crawl",
        "get",
        "admin",
        "Crawler overview (disabled unless crawl.enabled)",
    ),
    (
        "/api/v1/admin/crawl/seeds/{id}/run",
        "post",
        "admin",
        "Run a seed",
    ),
    (
        "/api/v1/admin/crawl/seeds/{id}/pause",
        "post",
        "admin",
        "Pause a seed",
    ),
    (
        "/api/v1/admin/crawl/seeds/{id}/resume",
        "post",
        "admin",
        "Resume a seed",
    ),
    (
        "/api/v1/admin/crawl/seeds/{id}/dry-run",
        "post",
        "admin",
        "Dry-run a seed",
    ),
    (
        "/api/v1/admin/crawl/runs/{id}/pause",
        "post",
        "admin",
        "Pause a run",
    ),
    (
        "/api/v1/admin/crawl/runs/{id}/resume",
        "post",
        "admin",
        "Resume a run",
    ),
    (
        "/api/v1/admin/crawl/runs/{id}/cancel",
        "post",
        "admin",
        "Cancel a run",
    ),
    (
        "/api/v1/admin/crawl/hosts/{host}/block",
        "post",
        "admin",
        "Block a host",
    ),
    (
        "/api/v1/admin/crawl/hosts/{host}/unblock",
        "post",
        "admin",
        "Unblock a host",
    ),
    ("/api/v1/admin/logs", "get", "admin", "Recent log lines"),
    ("/api/v1/admin/backups", "get", "admin", "Backups"),
    ("/api/v1/admin/backups", "post", "admin", "Create a backup"),
    (
        "/api/v1/admin/backups/{id}",
        "delete",
        "admin",
        "Delete a backup",
    ),
    (
        "/api/v1/admin/backups/{id}/verify",
        "post",
        "admin",
        "Verify a backup",
    ),
    ("/api/v1/admin/takedowns", "get", "admin", "Takedown queue"),
    (
        "/api/v1/admin/takedowns",
        "post",
        "admin",
        "Record a takedown request",
    ),
    (
        "/api/v1/admin/takedowns/{id}",
        "get",
        "admin",
        "One takedown",
    ),
    (
        "/api/v1/admin/takedowns/{id}/preview",
        "get",
        "admin",
        "What applying would remove",
    ),
    (
        "/api/v1/admin/takedowns/{id}/apply",
        "post",
        "admin",
        "Apply a takedown (blocks the blob)",
    ),
    (
        "/api/v1/admin/takedowns/{id}/reject",
        "post",
        "admin",
        "Reject a takedown",
    ),
];

pub fn document() -> Value {
    let mut paths: Map<String, Value> = Map::new();
    for (path, method, access, summary) in OPERATIONS {
        let entry = paths
            .entry((*path).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(methods) = entry {
            methods.insert(
                (*method).to_string(),
                json!({
                    "summary": summary,
                    "x-access": access,
                    "responses": { "default": { "description": "See the handler; schemas are not described." } },
                }),
            );
        }
    }
    if let Some(Value::Object(methods)) = paths.get_mut("/api/v1/uploads/{id}/warc") {
        methods.insert(
            "post".to_string(),
            json!({
                "summary": "Queue WARC indexing for a completed upload",
                "x-access": "write",
                "requestBody": {
                    "required": false,
                    "content": { "application/json": { "schema": { "type": "object" } } }
                },
                "responses": {
                    "200": {
                        "description": "WARC indexing job queued (or the existing job returned)",
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["upload_id", "job_id", "item_id", "filename"],
                                    "properties": {
                                        "upload_id": { "type": "string" },
                                        "job_id": { "type": "string" },
                                        "item_id": { "type": "string" },
                                        "blob_hash": { "type": "string" },
                                        "filename": { "type": "string" },
                                        "message": { "type": "string", "nullable": true }
                                    }
                                }
                            }
                        }
                    },
                    "404": { "description": "Upload not found or not owned by the caller" },
                    "422": {
                        "description": "Not a .warc/.warc.gz upload, invalid WARC bytes, or incomplete upload"
                    }
                }
            }),
        );
        methods.insert(
            "get".to_string(),
            json!({
                "summary": "WARC indexing job status and result (owner or admin)",
                "x-access": "write",
                "responses": {
                    "200": {
                        "description": "Indexing job status, progress and result",
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["upload_id", "job_id", "status", "filename"],
                                    "properties": {
                                        "upload_id": { "type": "string" },
                                        "job_id": { "type": "string" },
                                        "status": { "type": "string" },
                                        "item_id": { "type": "string", "nullable": true },
                                        "filename": { "type": "string" },
                                        "records": { "type": "integer", "nullable": true },
                                        "responses": { "type": "integer", "nullable": true },
                                        "progress": { "type": "object", "nullable": true },
                                        "error": { "type": "string", "nullable": true }
                                    }
                                }
                            }
                        }
                    },
                    "404": { "description": "Upload or WARC indexing job not found" }
                }
            }),
        );
    }
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "LocalWayback API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Paths, methods and required access only. Request and response schemas are not described. Errors use application/problem+json. Cookie sessions need an X-CSRF-Token header on mutations; bearer tokens do not.",
        },
        "paths": Value::Object(paths),
    })
}

pub async fn spec() -> Json<Value> {
    Json(document())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_literals(source: &str) -> Vec<String> {
        let mut found = Vec::new();
        for needle in ["\"/api/v1/", "\"/feeds/"] {
            for (start, _) in source.match_indices(needle) {
                let rest = &source[start + 1..];
                if let Some(end) = rest.find('"') {
                    let literal = &rest[..end];
                    if !literal.contains(' ') && !literal.ends_with('/') {
                        found.push(literal.to_string());
                    }
                }
            }
        }
        found
    }

    #[test]
    fn every_routed_path_is_listed() {
        let doc = document();
        let paths = doc["paths"].as_object().expect("paths");
        let mut sources = String::new();
        sources.push_str(include_str!("mod.rs"));
        sources.push_str(include_str!("../../../admin/src/api.rs"));
        let literals = route_literals(&sources);
        assert!(literals.len() > 60, "route scan found {}", literals.len());
        for literal in literals {
            assert!(
                paths.contains_key(&literal),
                "{literal} is routed but not in the OpenAPI list"
            );
        }
    }

    #[test]
    fn document_is_well_formed() {
        let doc = document();
        assert_eq!(doc["openapi"], "3.1.0");
        let get = &doc["paths"]["/api/v1/items"]["get"];
        assert_eq!(get["x-access"], "read");
        assert!(doc["paths"]["/api/v1/items"]["post"].is_object());
        assert!(doc.get("components").is_none(), "no invented schemas");

        let warc = &doc["paths"]["/api/v1/uploads/{id}/warc"]["post"];
        let responses = warc["responses"].as_object().expect("responses");
        for code in ["200", "404", "422"] {
            assert!(responses.contains_key(code), "missing {code}");
        }
        assert!(
            responses["200"]["content"]["application/json"]["schema"]["properties"]["job_id"]
                .is_object()
        );
    }
}
