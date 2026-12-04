//! Torrent metadata integration tests: parse, validate, dedupe, magnets and
//! the "no fake file dedupe" rule.

use localwayback_ingest::IngestService;
use localwayback_testing::test_env;
use localwayback_torrent::{
    SourceSpec, TorrentService, model::TorrentIngestResult, parse_magnet, parse_torrent, repo,
};

fn benc_str(value: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", value.len()).into_bytes();
    out.extend_from_slice(value);
    out
}

fn benc_int(value: i64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

fn benc_list(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![b'l'];
    for item in items {
        out.extend_from_slice(item);
    }
    out.push(b'e');
    out
}

fn benc_dict(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![b'd'];
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    for (key, value) in sorted {
        out.extend_from_slice(&benc_str(key.as_bytes()));
        out.extend_from_slice(value);
    }
    out.push(b'e');
    out
}

fn v1_info(name: &str, piece_length: i64, pieces: &[u8], files: &[(&str, u64)]) -> Vec<u8> {
    let file_entries: Vec<Vec<u8>> = files
        .iter()
        .map(|(path, size)| {
            benc_dict(&[
                ("length", benc_int(*size as i64)),
                ("path", benc_list(&[benc_str(path.as_bytes())])),
            ])
        })
        .collect();
    benc_dict(&[
        ("name", benc_str(name.as_bytes())),
        ("piece length", benc_int(piece_length)),
        ("pieces", benc_str(pieces)),
        ("files", benc_list(&file_entries)),
    ])
}

fn wrap(info: &[u8], extra: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut entries = vec![("info", info.to_vec())];
    entries.extend_from_slice(extra);
    benc_dict(&entries)
}

fn simple_torrent() -> Vec<u8> {
    let pieces = vec![0x11u8; 40];
    let info = v1_info(
        "fixture",
        16_384,
        &pieces,
        &[("one.txt", 16_384), ("two.bin", 16_384)],
    );
    wrap(
        &info,
        &[
            ("announce", benc_str(b"http://tracker.example/announce")),
            (
                "announce-list",
                benc_list(&[benc_list(&[benc_str(
                    b"http://tracker.example/announce",
                )])]),
            ),
            ("url-list", benc_str(b"https://seed.example/files")),
        ],
    )
}

fn hybrid_torrent() -> Vec<u8> {
    let info = benc_dict(&[
        ("name", benc_str(b"hybrid.bin")),
        ("piece length", benc_int(16_384)),
        ("pieces", benc_str(&[0x22u8; 20])),
        (
            "files",
            benc_list(&[benc_dict(&[
                ("length", benc_int(100)),
                ("path", benc_list(&[benc_str(b"hybrid.bin")])),
            ])]),
        ),
        ("meta version", benc_int(2)),
        (
            "file tree",
            benc_dict(&[(
                "hybrid.bin",
                benc_dict(&[("", benc_dict(&[("length", benc_int(100))]))]),
            )]),
        ),
    ]);
    wrap(&info, &[])
}

async fn service(env: &localwayback_testing::TestEnv) -> TorrentService {
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    TorrentService::new(env.pool.clone(), ingest)
}

async fn add(
    service: &TorrentService,
    bytes: Vec<u8>,
    filename: &str,
) -> Result<TorrentIngestResult, localwayback_torrent::TorrentError> {
    service
        .add_bytes(
            bytes,
            filename,
            SourceSpec::upload(format!("/tmp/{filename}")),
            "test",
        )
        .await
}

async fn scalar(env: &localwayback_testing::TestEnv, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&env.pool)
        .await
        .expect("scalar")
}

#[tokio::test]
async fn valid_v1_indexes_files_trackers_and_dedupes_the_torrent_blob() {
    let env = test_env().await;
    let service = service(&env).await;
    let bytes = simple_torrent();

    let first = add(&service, bytes.clone(), "fixture.torrent")
        .await
        .expect("import");
    assert!(!first.deduplicated);
    assert_eq!(first.file_count, 2);
    assert_eq!(first.total_bytes, 32_768);
    assert_eq!(first.state, "indexed");
    let blob = first.torrent_blob_hash.clone().expect("torrent blob");
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrents").await, 1);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM blobs").await, 1);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM items").await, 1);

    let detail = repo::detail(&env.pool, &first.info_hash)
        .await
        .expect("detail")
        .expect("row");
    assert_eq!(detail.files.len(), 2);
    assert!(detail.files.iter().all(|file| file.state == "missing"));
    assert!(detail.files.iter().all(|file| file.blob_hash.is_none()));
    assert_eq!(detail.trackers.len(), 1, "duplicate announce is collapsed");
    assert_eq!(detail.webseeds.len(), 1);
    assert_eq!(detail.sources.len(), 1);

    let second = add(&service, bytes, "fixture-copy.torrent")
        .await
        .expect("re-import");
    assert!(second.deduplicated);
    assert_eq!(second.info_hash, first.info_hash);
    assert_eq!(second.torrent_blob_hash.as_deref(), Some(blob.as_str()));
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrents").await, 1);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM blobs").await, 1);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM items").await, 1);
    assert_eq!(
        scalar(&env, "SELECT COUNT(*) FROM torrent_source_links").await,
        1
    );
}

#[test]
fn hybrid_torrent_reports_both_info_hashes() {
    let bytes = hybrid_torrent();
    let parsed = parse_torrent(&bytes).expect("hybrid");
    assert!(parsed.is_hybrid);
    assert_eq!(parsed.info_hash.len(), 40);
    assert_eq!(parsed.info_hash_v2.as_deref().map(str::len), Some(64));
    assert_eq!(parsed.files.len(), 1);
    assert_eq!(parsed.total_bytes, 100);

    let info_start = bytes
        .windows(4)
        .position(|window| window == b"4:info")
        .expect("info key")
        + 6;
    let info_end = bytes.len() - 1;
    let raw = &bytes[info_start..info_end];
    use sha2::Digest;
    assert_eq!(parsed.info_hash, format!("{:x}", sha1::Sha1::digest(raw)));
    assert_eq!(
        parsed.info_hash_v2.as_deref(),
        Some(format!("{:x}", sha2::Sha256::digest(raw)).as_str())
    );
}

#[tokio::test]
async fn malformed_torrents_are_rejected_with_a_reason_and_no_row() {
    let env = test_env().await;
    let service = service(&env).await;

    let missing_info = benc_dict(&[("name", benc_str(b"nothing"))]);
    let wrong_piece_length = wrap(
        &v1_info("x", 1_000, &[0u8; 20], &[("x", 1)]),
        &[],
    );
    let piece_mismatch = wrap(
        &v1_info("x", 16_384, &[0u8; 20], &[("x", 32_768)]),
        &[],
    );
    let traversal = {
        let info = benc_dict(&[
            ("name", benc_str(b"x")),
            ("piece length", benc_int(16_384)),
            ("pieces", benc_str(&[0u8; 20])),
            (
                "files",
                benc_list(&[benc_dict(&[
                    ("length", benc_int(1)),
                    (
                        "path",
                        benc_list(&[
                            benc_str(b".."),
                            benc_str(b"etc"),
                            benc_str(b"passwd"),
                        ]),
                    ),
                ])]),
            ),
        ]);
        wrap(&info, &[])
    };
    let nul_path = {
        let info = benc_dict(&[
            ("name", benc_str(b"x")),
            ("piece length", benc_int(16_384)),
            ("pieces", benc_str(&[0u8; 20])),
            (
                "files",
                benc_list(&[benc_dict(&[
                    ("length", benc_int(1)),
                    ("path", benc_list(&[benc_str(b"bad\0name")])),
                ])]),
            ),
        ]);
        wrap(&info, &[])
    };
    let too_many_files = {
        let entries: Vec<Vec<u8>> = (0..100_001)
            .map(|index| {
                benc_dict(&[
                    ("length", benc_int(1)),
                    (
                        "path",
                        benc_list(&[benc_str(format!("file-{index:06}.bin").as_bytes())]),
                    ),
                ])
            })
            .collect();
        let info = benc_dict(&[
            ("name", benc_str(b"huge")),
            ("piece length", benc_int(16_384)),
            ("pieces", benc_str(&[0u8; 140])),
            ("files", benc_list(&entries)),
        ]);
        wrap(&info, &[])
    };

    let cases: [(&str, Vec<u8>, &str); 6] = [
        ("missing-info", missing_info, "missing info"),
        ("bad-piece-length", wrong_piece_length, "piece length"),
        ("piece-mismatch", piece_mismatch, "pieces contains"),
        ("traversal", traversal, "traversal"),
        ("nul", nul_path, "control character"),
        ("too-many-files", too_many_files, "more than 100000 files"),
    ];
    for (name, bytes, expected) in cases {
        let err = add(&service, bytes, &format!("{name}.torrent"))
            .await
            .expect_err(name);
        assert!(
            err.to_string().contains(expected),
            "{name}: {err} should mention {expected:?}"
        );
    }
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrents").await, 0);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrent_files").await, 0);
    assert_eq!(
        scalar(
            &env,
            "SELECT COUNT(*) FROM audit_log WHERE action = 'torrent.reject'",
        )
        .await,
        6
    );
}

#[tokio::test]
async fn two_torrents_sharing_a_path_do_not_fake_file_dedupe() {
    let env = test_env().await;
    let service = service(&env).await;

    let first = add(&service, simple_torrent(), "first.torrent")
        .await
        .expect("first");
    let second_info = v1_info(
        "other",
        16_384,
        &[0x33u8; 40],
        &[("one.txt", 16_384), ("two.bin", 16_384)],
    );
    let second = add(
        &service,
        wrap(&second_info, &[]),
        "second.torrent",
    )
    .await
    .expect("second");
    assert_ne!(first.info_hash, second.info_hash);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrents").await, 2);
    let first_files = repo::files(&env.pool, &first.info_hash)
        .await
        .expect("first files");
    let second_files = repo::files(&env.pool, &second.info_hash)
        .await
        .expect("second files");
    assert_eq!(first_files.len(), 2);
    assert_eq!(second_files.len(), 2);
    for file in first_files.iter().chain(second_files.iter()) {
        assert!(file.blob_hash.is_none(), "no fake blob match");
        assert_eq!(file.state, "missing");
    }
    assert_eq!(
        scalar(
            &env,
            "SELECT COUNT(*) FROM torrent_files WHERE blob_hash IS NOT NULL",
        )
        .await,
        0
    );
}

#[tokio::test]
async fn magnet_stays_metadata_only_and_merges_sources() {
    let env = test_env().await;
    let service = service(&env).await;
    let uri = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Magnet%20Test&tr=http%3A%2F%2Ftracker.example%2Fa&ws=https%3A%2F%2Fseed.example%2Ffile";
    let parsed = parse_magnet(uri).expect("magnet");
    assert_eq!(parsed.trackers.len(), 1);
    let first = service.add_magnet(uri).await.expect("magnet import");
    assert_eq!(first.state, "discovered");
    assert_eq!(first.file_count, 0);
    assert!(first.torrent_blob_hash.is_none());
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM blobs").await, 0);

    let second = service.add_magnet(uri).await.expect("duplicate magnet");
    assert!(second.deduplicated);
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrents").await, 1);
    let detail = repo::detail(&env.pool, &first.info_hash)
        .await
        .expect("detail")
        .expect("row");
    assert_eq!(detail.trackers.len(), 1);
    assert_eq!(detail.webseeds.len(), 1);
    assert_eq!(detail.sources.len(), 1);
}

#[tokio::test]
async fn import_file_path_records_the_torrent_and_ignores_symlinks() {
    let env = test_env().await;
    let service = service(&env).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("fixture.torrent");
    std::fs::write(&path, simple_torrent()).expect("write");
    let result = service.add_file(&path).await.expect("file import");
    assert_eq!(result.file_count, 2);

    #[cfg(unix)]
    {
        let link = dir.path().join("link.torrent");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        let err = service.add_file(&link).await.expect_err("symlink");
        assert!(err.to_string().contains("symlink"));
    }
}

#[tokio::test]
async fn unavailable_ia_helper_reports_remote_failure_without_a_row() {
    // A deliberately invalid identifier is rejected before any network access.
    let env = test_env().await;
    let service = service(&env).await;
    let err = service.add_ia("../etc/passwd").await.expect_err("invalid");
    assert!(err.to_string().contains("identifier"));
    assert_eq!(scalar(&env, "SELECT COUNT(*) FROM torrents").await, 0);
}
