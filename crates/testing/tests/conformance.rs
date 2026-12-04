//! Backend conformance suite: LocalFs, in-memory fake, and S3 when configured.

use std::sync::Arc;

use localwayback_core::config::TierConfig;
use localwayback_storage::backend::StorageBackend;
use localwayback_storage::local::LocalFsBackend;
use localwayback_testing::{InMemoryBackend, backend_conformance_suite};

#[tokio::test]
async fn local_fs_conformance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend: Arc<dyn StorageBackend> =
        Arc::new(LocalFsBackend::new("local-fs", dir.path()).expect("backend"));
    backend_conformance_suite(backend).await;
}

#[tokio::test]
async fn in_memory_fake_conformance() {
    let backend: Arc<dyn StorageBackend> = InMemoryBackend::new("memory");
    backend_conformance_suite(backend).await;
}

#[tokio::test]
async fn s3_conformance_when_configured() {
    let Ok(endpoint) = std::env::var("S3_TEST_ENDPOINT") else {
        eprintln!("S3_TEST_ENDPOINT unset; skipping S3 conformance");
        return;
    };
    let bucket =
        std::env::var("S3_TEST_BUCKET").unwrap_or_else(|_| "localwayback-test".to_string());
    let tier = TierConfig {
        name: "s3-test".to_string(),
        backend: "s3".to_string(),
        role: "cold".to_string(),
        priority: 90,
        bucket: Some(bucket),
        endpoint: Some(endpoint),
        region: Some(std::env::var("S3_TEST_REGION").unwrap_or_else(|_| "us-east-1".to_string())),
        access_key: Some(localwayback_core::config::SecretString::new(
            std::env::var("S3_TEST_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".to_string()),
        )),
        secret_key: Some(localwayback_core::config::SecretString::new(
            std::env::var("S3_TEST_SECRET_KEY").unwrap_or_else(|_| "minioadmin".to_string()),
        )),
        path_style: true,
        allow_http: true,
        ..TierConfig::default()
    };
    let backend: Arc<dyn StorageBackend> =
        Arc::new(localwayback_storage::s3::S3Backend::from_config(&tier).expect("s3 backend"));
    backend_conformance_suite(backend).await;
}
