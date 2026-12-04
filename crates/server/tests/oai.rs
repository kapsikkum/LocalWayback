//! OAI-PMH 2.0 endpoint: verbs, public visibility, sets, metadata and paging.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use localwayback_app::AppState;
use localwayback_core::config::{Config, DatabaseConfig, ServerConfig};
use localwayback_core::db;
use localwayback_core::ids::now_ms;
use localwayback_core::repos::items::{self, NewItem};
use localwayback_core::repos::{collections, tags};
use localwayback_ingest::{IngestRequest, IngestService};
use localwayback_server::{ServeSettings, build_app};
use localwayback_storage::StorageRouter;
use tempfile::TempDir;
use tower::ServiceExt;

struct Fixture {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = db::connect(&DatabaseConfig {
        url: format!("sqlite://{}", dir.path().join("oai.db").display()),
        max_connections: 4,
    })
    .await
    .expect("connect");
    db::migrate(&pool).await.expect("migrate");

    let mut config = Config::default();
    config.storage.data_dir = dir.path().join("data");
    config.storage.tiers[0].root = Some(dir.path().join("hot"));
    config.server.base_url = "http://archive.test".to_string();
    let router = Arc::new(
        StorageRouter::new(&config.storage, pool.clone(), None)
            .await
            .expect("router"),
    );
    let data_dir = dir.path().join("data");
    let ingest = IngestService::new(
        pool.clone(),
        router.clone(),
        &data_dir,
        config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        pool,
        router,
        ingest,
        Arc::new(config),
        data_dir,
        false,
        None,
        None,
    );
    let app = build_app(
        state.clone(),
        &ServeSettings::from_config(&ServerConfig::default()),
    );
    Fixture {
        _dir: dir,
        state,
        app,
    }
}

async fn ingest(state: &AppState, title: &str, filename: &str, bytes: &[u8]) -> String {
    state
        .ingest
        .ingest_stream(
            Box::pin(std::io::Cursor::new(bytes.to_vec())),
            IngestRequest {
                title: Some(title.to_string()),
                size_hint: Some(bytes.len() as u64),
                ..IngestRequest::new(filename)
            },
        )
        .await
        .expect("ingest")
        .item_id
}

async fn get(app: &Router, uri: &str) -> (StatusCode, String, axum::http::HeaderMap) {
    let response = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string(), headers)
}

#[tokio::test]
async fn identify_lists_sets_and_formats() {
    let fixture = fixture().await;
    let collection = collections::create(
        &fixture.state.pool,
        "local-web",
        "Local web",
        Some("Community sites"),
        None,
    )
    .await
    .expect("collection");

    let (status, body, headers) = get(&fixture.app, "/oai?verb=Identify").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/xml; charset=utf-8")
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(body.starts_with("<?xml version=\"1.0\""));
    assert!(body.contains("http://www.openarchives.org/OAI/2.0/"));
    assert!(body.contains("<protocolVersion>2.0</protocolVersion>"));
    assert!(body.contains("<repositoryName>LocalWayback</repositoryName>"));
    assert!(body.contains("http://archive.test/oai"));

    let (_, sets, _) = get(&fixture.app, "/oai?verb=ListSets").await;
    assert!(sets.contains("<setSpec>local-web</setSpec>"), "{sets}");
    assert!(sets.contains("<setName>Local web</setName>"));
    assert!(sets.contains("Community sites"));

    let (_, formats, _) = get(&fixture.app, "/oai?verb=ListMetadataFormats").await;
    assert!(formats.contains("<metadataPrefix>oai_dc</metadataPrefix>"));
    assert!(formats.contains("<metadataPrefix>localwayback</metadataPrefix>"));

    let (_, bad_verb, _) = get(&fixture.app, "/oai?verb=NoSuchVerb").await;
    assert!(bad_verb.contains("code=\"badVerb\""), "{bad_verb}");

    let (_, missing_verb, _) = get(&fixture.app, "/oai").await;
    assert!(missing_verb.contains("code=\"badVerb\""));

    let (_, unknown_arg, _) = get(&fixture.app, "/oai?verb=Identify&banana=1").await;
    assert!(
        unknown_arg.contains("code=\"badArgument\""),
        "{unknown_arg}"
    );

    let (_, duplicate, _) = get(&fixture.app, "/oai?verb=Identify&verb=ListSets").await;
    assert!(duplicate.contains("code=\"badArgument\""), "{duplicate}");

    // The set is real and can filter an empty repository honestly.
    let (_, empty_set, _) = get(
        &fixture.app,
        "/oai?verb=ListRecords&metadataPrefix=oai_dc&set=local-web",
    )
    .await;
    assert!(empty_set.contains("<ListRecords>"));
    assert!(!empty_set.contains("<record>"), "{empty_set}");
    let _ = collection;
}

#[tokio::test]
async fn only_public_live_items_are_listed_and_gotten() {
    let fixture = fixture().await;
    let public = ingest(&fixture.state, "visible-alpha", "alpha.txt", b"alpha").await;
    let private = ingest(&fixture.state, "hidden-beta", "beta.txt", b"beta").await;
    let unlisted = ingest(&fixture.state, "hidden-gamma", "gamma.txt", b"gamma").await;
    let embargoed = ingest(&fixture.state, "hidden-delta", "delta.txt", b"delta").await;
    let deleted = ingest(&fixture.state, "hidden-epsilon", "epsilon.txt", b"epsilon").await;

    let now = now_ms();
    sqlx::query("UPDATE items SET visibility = 'private' WHERE id = ?")
        .bind(&private)
        .execute(&fixture.state.pool)
        .await
        .expect("private");
    sqlx::query("UPDATE items SET visibility = 'unlisted' WHERE id = ?")
        .bind(&unlisted)
        .execute(&fixture.state.pool)
        .await
        .expect("unlisted");
    sqlx::query("UPDATE items SET embargo_until = ? WHERE id = ?")
        .bind(now + 3_600_000)
        .bind(&embargoed)
        .execute(&fixture.state.pool)
        .await
        .expect("embargo");
    sqlx::query("UPDATE items SET deleted_at = ?, takedown_notice = 'gone' WHERE id = ?")
        .bind(now)
        .bind(&deleted)
        .execute(&fixture.state.pool)
        .await
        .expect("delete");

    let tag_id = tags::ensure(&fixture.state.pool, "topic", "oai")
        .await
        .expect("tag");
    tags::attach_item(&fixture.state.pool, &public, &tag_id)
        .await
        .expect("attach");

    let (_, records, _) = get(&fixture.app, "/oai?verb=ListRecords&metadataPrefix=oai_dc").await;
    assert!(records.contains("visible-alpha"), "{records}");
    assert!(records.contains("<dc:subject>topic:oai</dc:subject>"));
    for hidden in [
        "hidden-beta",
        "hidden-gamma",
        "hidden-delta",
        "hidden-epsilon",
    ] {
        assert!(!records.contains(hidden), "{hidden} leaked: {records}");
    }

    let (_, identifiers, _) = get(
        &fixture.app,
        "/oai?verb=ListIdentifiers&metadataPrefix=oai_dc",
    )
    .await;
    assert!(identifiers.contains(&public));
    assert!(!identifiers.contains(&private));

    let (_, local, _) = get(
        &fixture.app,
        "/oai?verb=ListRecords&metadataPrefix=localwayback",
    )
    .await;
    assert!(local.contains("localwayback:record"), "{local}");
    assert!(local.contains("bytes"));
    assert!(local.contains("visibility"));
    assert!(local.contains("topic:oai"));

    let identifier = format!("oai:localwayback:{public}");
    let uri = format!(
        "/oai?verb=GetRecord&metadataPrefix=oai_dc&identifier={}",
        identifier.replace(':', "%3A")
    );
    let (_, record, _) = get(&fixture.app, &uri).await;
    assert!(record.contains("visible-alpha"), "{record}");
    assert!(record.contains("<GetRecord>"));

    let private_uri = format!(
        "/oai?verb=GetRecord&metadataPrefix=oai_dc&identifier={}",
        private
    );
    let (_, missing, _) = get(&fixture.app, &private_uri).await;
    assert!(missing.contains("code=\"idDoesNotExist\""), "{missing}");
    assert!(!missing.contains("hidden-beta"));
}

#[tokio::test]
async fn resumption_token_pages_every_public_item_once() {
    let fixture = fixture().await;
    for index in 0..105 {
        let item = NewItem {
            original_filename: Some(format!("item-{index:03}.txt")),
            size_bytes: Some(index + 1),
            ..NewItem::new(format!("paged-{index:03}"), "upload", "upload")
        };
        items::insert(&fixture.state.pool, &item)
            .await
            .expect("item");
    }

    let (_, first, _) = get(
        &fixture.app,
        "/oai?verb=ListIdentifiers&metadataPrefix=oai_dc",
    )
    .await;
    assert_eq!(first.matches("<identifier>").count(), 100, "{first}");
    assert!(first.contains("completeListSize=\"105\""));
    assert!(first.contains("cursor=\"0\""));
    let token = first
        .split("<resumptionToken")
        .nth(1)
        .and_then(|rest| rest.split_once('>'))
        .and_then(|(_, rest)| rest.split_once("</resumptionToken>"))
        .map(|(token, _)| token.to_string())
        .expect("resumption token");
    assert!(!token.is_empty());

    let uri = format!("/oai?verb=ListIdentifiers&resumptionToken={token}");
    let (_, second, _) = get(&fixture.app, &uri).await;
    assert_eq!(second.matches("<identifier>").count(), 5, "{second}");
    // The final page has no resumption token, so no cursor attribute.
    assert!(!second.contains("<resumptionToken"));
    assert!(!second.contains("code=\"badArgument\""));

    let repeated =
        format!("/oai?verb=ListIdentifiers&resumptionToken={token}&metadataPrefix=oai_dc");
    let (_, bad, _) = get(&fixture.app, &repeated).await;
    assert!(bad.contains("code=\"badArgument\""), "{bad}");
}

#[tokio::test]
async fn unknown_prefix_and_bad_dates_are_reported() {
    let fixture = fixture().await;
    let (_, prefix, _) = get(&fixture.app, "/oai?verb=ListRecords&metadataPrefix=mods").await;
    assert!(
        prefix.contains("code=\"cannotDisseminateFormat\""),
        "{prefix}"
    );

    let (_, dates, _) = get(
        &fixture.app,
        "/oai?verb=ListRecords&metadataPrefix=oai_dc&from=2026-13-40",
    )
    .await;
    assert!(dates.contains("code=\"badArgument\""), "{dates}");
}

#[tokio::test]
async fn control_characters_in_titles_cannot_break_the_xml() {
    let fixture = fixture().await;
    let id = ingest(&fixture.state, "plain", "plain.txt", b"plain bytes").await;
    items::update(
        &fixture.state.pool,
        &id,
        Some("bad\u{1}title \u{b} & <x>"),
        Some("desc\u{2}ription"),
        None,
    )
    .await
    .expect("update");

    let (status, body, _) = get(&fixture.app, "/oai?verb=ListRecords&metadataPrefix=oai_dc").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body
            .chars()
            .any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r')),
        "no XML-invalid control characters in the response"
    );
    assert!(body.contains("badtitle  &amp; &lt;x&gt;"), "{body}");
    assert!(body.contains("description"));

    let (_, body, _) = get(
        &fixture.app,
        "/oai?verb=ListRecords&metadataPrefix=localwayback",
    )
    .await;
    assert!(
        !body
            .chars()
            .any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
    );
}

fn forged_token(set: Option<&str>, prefix: &str) -> String {
    let json = serde_json::json!({
        "offset": 0,
        "last_created": 0,
        "last_id": "",
        "from": null,
        "until": null,
        "set": set,
        "prefix": prefix,
    })
    .to_string();
    let hex: String = json.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("v1.{hex}")
}

#[tokio::test]
async fn forged_resumption_tokens_cannot_reach_unlisted_sets_or_formats() {
    let fixture = fixture().await;
    ingest(&fixture.state, "one", "one.txt", b"one").await;

    let unknown_set = forged_token(Some("01NOSUCHCOLLECTION000000000"), "oai_dc");
    let (_, body, _) = get(
        &fixture.app,
        &format!("/oai?verb=ListRecords&resumptionToken={unknown_set}"),
    )
    .await;
    assert!(body.contains("badArgument"), "{body}");

    let bad_prefix = forged_token(None, "../../etc/passwd");
    let (_, body, _) = get(
        &fixture.app,
        &format!("/oai?verb=ListRecords&resumptionToken={bad_prefix}"),
    )
    .await;
    assert!(body.contains("badArgument"), "{body}");

    let fine = forged_token(None, "oai_dc");
    let (_, body, _) = get(
        &fixture.app,
        &format!("/oai?verb=ListRecords&resumptionToken={fine}"),
    )
    .await;
    assert!(body.contains("<ListRecords>"), "{body}");
}
