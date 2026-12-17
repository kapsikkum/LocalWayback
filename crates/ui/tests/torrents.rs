//! Real `/torrents` routes: rows come from SQLite, not fixtures, and an
//! unarchived torrent says so.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use localwayback_app::AppState;
use localwayback_ingest::IngestService;
use localwayback_testing::test_env;
use localwayback_torrent::{SourceSpec, TorrentService, gate};
use tower::ServiceExt;

fn benc_str(value: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", value.len()).into_bytes();
    out.extend_from_slice(value);
    out
}

fn benc_int(value: i64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

fn benc_dict(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut out = vec![b'd'];
    for (key, value) in sorted {
        out.extend_from_slice(&benc_str(key.as_bytes()));
        out.extend_from_slice(value);
    }
    out.push(b'e');
    out
}

fn fixture_torrent() -> Vec<u8> {
    let info = benc_dict(&[
        ("name", benc_str(b"UI Fixture")),
        ("piece length", benc_int(16_384)),
        ("pieces", benc_str(&[0u8; 20])),
        ("files", {
            let mut list = vec![b'l'];
            list.extend_from_slice(&benc_dict(&[
                ("length", benc_int(100)),
                ("path", {
                    let mut path = vec![b'l'];
                    path.extend_from_slice(&benc_str(b"readme.txt"));
                    path.push(b'e');
                    path
                }),
            ]));
            list.push(b'e');
            list
        }),
    ]);
    benc_dict(&[
        ("info", info),
        ("announce", benc_str(b"http://tracker.example/announce")),
    ])
}

async fn app() -> (tempfile::TempDir, Arc<AppState>, String) {
    let mut env = test_env().await;
    env.config.torrents.enabled = true;
    gate::acknowledge_torrents(&env.pool, "ui-test")
        .await
        .expect("torrent acknowledgement");
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let torrent = TorrentService::new(env.pool.clone(), ingest.clone());
    let imported = torrent
        .add_bytes(
            fixture_torrent(),
            "ui-fixture.torrent",
            SourceSpec::upload("ui-fixture.torrent"),
            "test",
        )
        .await
        .expect("import");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    let hash = imported.info_hash;
    // Keep the TempDir alive with the state's database/data files.
    let dir = env.dir;
    (dir, state, hash)
}

async fn get(state: Arc<AppState>, path: &str) -> (StatusCode, String) {
    let response = localwayback_ui::router(state)
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .expect("response");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, String::from_utf8(body.to_vec()).expect("utf8"))
}

async fn get_full(state: Arc<AppState>, path: &str) -> (StatusCode, String, axum::http::HeaderMap) {
    let response = localwayback_ui::router(state)
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        String::from_utf8(body.to_vec()).expect("utf8"),
        headers,
    )
}

async fn post_form(state: Arc<AppState>, path: &str, body: &str) -> StatusCode {
    localwayback_ui::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .expect("response")
        .status()
}

#[tokio::test]
async fn torrent_index_and_detail_are_real_and_honest() {
    let (_dir, state, hash) = app().await;
    let (status, html) = get(state.clone(), "/torrents").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("UI Fixture"), "real row missing: {html}");
    assert!(html.contains(&hash), "info hash missing");
    assert!(!html.contains("18,402 torrents"), "fixture summary remains");
    assert!(
        !html.contains("e7712a0c3b4d5e6f7a8b9c0d1e2f3a4b5c6d41fe"),
        "fixture torrent remains"
    );

    let (status, detail) = get(state.clone(), &format!("/torrents/{hash}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(detail.contains("Content not archived"), "{detail}");
    assert!(detail.contains("readme.txt"));
    assert!(detail.contains("0% held"));
    assert!(!detail.contains("Piece map"), "no fake piece map");
    assert!(!detail.contains("Peers"), "no fake peers");

    let (status, missing) = get(
        state.clone(),
        "/torrents/0000000000000000000000000000000000000000",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(missing.contains("Back to the archive"));
}

#[tokio::test]
async fn disabled_routes_show_setup_and_hide_fixture_torrent_panel() {
    let env = test_env().await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    let (status, html) = get(state.clone(), "/torrents").await;
    // The route exists and explains the opt-in; it is not a 404.
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Torrent support is disabled on this instance"));
    assert!(!html.contains("e7712a0c3b4d5e6f7a8b9c0d1e2f3a4b5c6d41fe"));
    let (status, detail) = get(
        state.clone(),
        "/torrents/0000000000000000000000000000000000000000",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(detail.contains("Torrent support is disabled on this instance"));
    let (status, _setup, headers) = get_full(state.clone(), "/setup/torrents").await;
    assert!(status.is_redirection());
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/torrents/setup")
    );
    let (status, setup) = get(state.clone(), "/torrents/setup").await;
    assert_eq!(status, StatusCode::OK);
    assert!(setup.contains("do not condone piracy"));
    assert!(setup.contains("I understand"));
    assert!(setup.contains("name=\"accept_torrents\""));
    assert!(setup.contains("name=\"accept_dht\""));
    assert_eq!(setup.matches("name=\"phrase\"").count(), 1);
    assert!(!setup.contains("href=\"/admin/torrents\""));
    assert!(setup.contains("Admin · DHT observation and blocklist"));
    let (_, ingest_page) = get(state.clone(), "/ingest").await;
    assert!(!ingest_page.contains("Torrent or magnet"));
    let (status, _admin, headers) = get_full(state, "/admin/torrents").await;
    assert!(status.is_redirection());
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/torrents/setup")
    );
}

#[tokio::test]
async fn setup_form_unlocks_enabled_config_and_dht_needs_its_own_ack() {
    let mut env = test_env().await;
    env.config.torrents.enabled = true;
    env.config.torrents.dht_enabled = true;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    let (status, _) = get(state.clone(), "/torrents").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "enabled config without ack stays off and explains why"
    );
    let (status, setup) = get(state.clone(), "/torrents/setup").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(setup.matches("name=\"phrase\"").count(), 1);
    assert_eq!(setup.matches("type=\"checkbox\"").count(), 2);
    // Old setup POST redirects to the merged page.
    assert_eq!(
        post_form(
            state.clone(),
            "/setup/torrents",
            "accept=yes&phrase=I+understand",
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let status = gate::status(&state.pool, &state.config)
        .await
        .expect("status");
    assert!(!status.effective, "old setup URL only redirects");
    assert_eq!(
        post_form(
            state.clone(),
            "/torrents/setup",
            "accept_torrents=yes&phrase=I+understand",
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let (status, _) = get(state.clone(), "/torrents").await;
    assert_eq!(status, StatusCode::OK);
    let (_, setup_before_dht) = get(state.clone(), "/torrents/setup").await;
    assert!(setup_before_dht.contains("DHT disabled — requires acknowledgement"));
    assert_eq!(
        post_form(
            state.clone(),
            "/torrents/setup",
            "accept_dht=yes&phrase=I+understand",
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let status = gate::status(&state.pool, &state.config)
        .await
        .expect("status");
    assert!(status.effective);
    assert!(status.dht_effective);
}

#[tokio::test]
async fn one_form_records_both_acknowledgements_with_one_phrase() {
    let mut env = test_env().await;
    env.config.torrents.enabled = true;
    env.config.torrents.dht_enabled = true;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    let state = AppState::new(
        env.pool.clone(),
        env.router.clone(),
        ingest,
        Arc::new(env.config.clone()),
        env.config.storage.data_dir.clone(),
        false,
        None,
        None,
    );
    assert_eq!(
        post_form(
            state.clone(),
            "/torrents/setup",
            "accept_torrents=yes&accept_dht=yes&phrase=I+understand",
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let status = gate::status(&state.pool, &state.config)
        .await
        .expect("status");
    assert!(status.effective);
    assert!(status.dht_effective);
    let (status, page) = get(state, "/torrents/setup").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Torrent acknowledged"));
    assert!(page.contains("DHT acknowledged"));
    assert!(!page.contains("name=\"phrase\""));
}

#[tokio::test]
async fn policy_select_persists_and_redirects() {
    let (_dir, state, hash) = app().await;
    let request = Request::builder()
        .method("POST")
        .uri(format!("/torrents/{hash}/policy"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("download_policy=files"))
        .unwrap();
    let response = localwayback_ui::router(state.clone())
        .oneshot(request)
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let record = localwayback_torrent::repo::get(&state.pool, &hash)
        .await
        .expect("policy query")
        .expect("torrent row");
    assert_eq!(record.download_policy, "files");
    let (_, body) = get(state, &format!("/torrents/{hash}")).await;
    assert!(body.contains("Current policy: <span class=\"mono\">files</span>"));
}
