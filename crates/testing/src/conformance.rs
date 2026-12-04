//! Shared conformance suite every storage backend must pass (§17).

use std::sync::Arc;

use localwayback_storage::backend::{BlobReader, StorageBackend};
use localwayback_storage::integrity::DualHasher;
use localwayback_storage::key::blob_key;
use sha2::Digest;

use crate::fake::read_to_vec;
use crate::fault::FaultyBackend;
use crate::harness::{PatternReader, pattern_byte};

/// Run put/get/head/delete/list/range/large-stream/interrupt and traversal
/// checks. Panics with a descriptive message on failure (test-only helper).
pub async fn backend_conformance_suite(backend: Arc<dyn StorageBackend>) {
    let name = backend.name().to_string();
    let unique = ulid::Ulid::new().to_string();
    let key_prefix = format!("_conformance/{unique}");

    // --- small object round trip
    let data = format!("conformance payload for {name}").into_bytes();
    let (blake3, sha256) = digests(&data);
    let key = blob_key(&blake3).expect("key");
    let receipt = backend
        .put_stream(&key, cursor(&data), Some(data.len() as u64))
        .await
        .unwrap_or_else(|err| panic!("{name}: put failed: {err}"));
    assert_eq!(receipt.bytes, data.len() as u64, "{name}: byte count");
    assert_eq!(receipt.blake3, blake3, "{name}: blake3");
    assert_eq!(receipt.sha256, sha256, "{name}: sha256");

    let meta = backend
        .head(&key)
        .await
        .unwrap_or_else(|err| panic!("{name}: head failed: {err}"))
        .unwrap_or_else(|| panic!("{name}: object missing after put"));
    assert_eq!(meta.size, data.len() as u64, "{name}: head size");

    let got = read_to_vec(
        backend
            .get_stream(&key, None)
            .await
            .unwrap_or_else(|err| panic!("{name}: get failed: {err}")),
    )
    .await;
    assert_eq!(got, data, "{name}: round trip");

    // --- ranges
    let range = localwayback_storage::backend::ByteRange::new(2, 8).expect("range");
    let slice = read_to_vec(
        backend
            .get_stream(&key, Some(range))
            .await
            .unwrap_or_else(|err| panic!("{name}: range get failed: {err}")),
    )
    .await;
    assert_eq!(&slice, &data[2..8], "{name}: range contents");

    let too_far =
        localwayback_storage::backend::ByteRange::new(4, data.len() as u64 + 10).expect("range");
    assert!(
        backend.get_stream(&key, Some(too_far)).await.is_err(),
        "{name}: range past EOF must fail"
    );

    // --- list
    let mut stream = backend
        .list("blobs/")
        .await
        .unwrap_or_else(|err| panic!("{name}: list failed: {err}"));
    {
        use futures::StreamExt;
        let mut found = false;
        while let Some(item) = stream.next().await {
            let item = item.unwrap_or_else(|err| panic!("{name}: list item: {err}"));
            if item.key == key {
                found = true;
            }
        }
        assert!(found, "{name}: listed object not found");
    }

    // --- large stream (4 MiB), hashed in one pass
    let large_size = 4 * 1024 * 1024u64;
    let large_seed = 7u8;
    let large_reader: BlobReader = Box::pin(PatternReader::new(large_size, large_seed));
    let large = backend
        .put_stream(
            &format!("{key_prefix}/large"),
            large_reader,
            Some(large_size),
        )
        .await
        .unwrap_or_else(|err| panic!("{name}: large put failed: {err}"));
    let (expected_blake3, expected_sha256) = hash_pattern(large_size, large_seed);
    assert_eq!(large.blake3, expected_blake3, "{name}: large blake3");
    assert_eq!(large.sha256, expected_sha256, "{name}: large sha256");
    let large_meta = backend
        .head(&format!("{key_prefix}/large"))
        .await
        .unwrap_or_else(|err| panic!("{name}: large head: {err}"))
        .unwrap_or_else(|| panic!("{name}: large object missing"));
    assert_eq!(large_meta.size, large_size, "{name}: large size");
    let mut large_reader = backend
        .get_stream(&format!("{key_prefix}/large"), None)
        .await
        .unwrap_or_else(|err| panic!("{name}: large get: {err}"));
    let mut hasher = DualHasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        use tokio::io::AsyncReadExt;
        let n = large_reader.read(&mut buffer).await.expect("large read");
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    let large_digests = hasher.finish();
    assert_eq!(
        large_digests.blake3_hex, expected_blake3,
        "{name}: large read hash"
    );
    assert_eq!(large_digests.bytes, large_size, "{name}: large read size");

    // --- empty object
    let empty_key = format!("{key_prefix}/empty");
    backend
        .put_stream(&empty_key, cursor(&[]), Some(0))
        .await
        .unwrap_or_else(|err| panic!("{name}: empty put: {err}"));
    let empty = read_to_vec(
        backend
            .get_stream(&empty_key, None)
            .await
            .unwrap_or_else(|err| panic!("{name}: empty get: {err}")),
    )
    .await;
    assert!(empty.is_empty(), "{name}: empty object");

    // --- size hint mismatch leaves no object
    let hint_key = format!("{key_prefix}/hint");
    assert!(
        backend
            .put_stream(&hint_key, cursor(&data), Some(data.len() as u64 + 1))
            .await
            .is_err(),
        "{name}: wrong size hint must fail"
    );
    assert!(
        backend
            .head(&hint_key)
            .await
            .unwrap_or_else(|err| panic!("{name}: hint head: {err}"))
            .is_none(),
        "{name}: object left behind after failed put"
    );

    // --- interrupted upload leaves no object
    let interrupted = FaultyBackend::failing_puts(backend.clone(), 512 * 1024);
    let interrupt_key = format!("{key_prefix}/interrupted");
    let result = interrupted
        .put_stream(
            &interrupt_key,
            Box::pin(PatternReader::new(2 * 1024 * 1024, 11)),
            Some(2 * 1024 * 1024),
        )
        .await;
    assert!(result.is_err(), "{name}: injected interruption must fail");
    assert!(
        backend
            .head(&interrupt_key)
            .await
            .unwrap_or_else(|err| panic!("{name}: interrupted head: {err}"))
            .is_none(),
        "{name}: object left behind after interrupted put"
    );

    // --- atomic move
    let move_from = format!("{key_prefix}/move-from");
    let move_to = format!("{key_prefix}/move-to");
    backend
        .put_stream(&move_from, cursor(&data), Some(data.len() as u64))
        .await
        .unwrap_or_else(|err| panic!("{name}: move put: {err}"));
    backend
        .move_object(&move_from, &move_to)
        .await
        .unwrap_or_else(|err| panic!("{name}: move: {err}"));
    assert!(
        backend.head(&move_from).await.expect("head").is_none(),
        "{name}: source still exists after move"
    );
    assert_eq!(
        read_to_vec(backend.get_stream(&move_to, None).await.expect("get")).await,
        data,
        "{name}: moved contents"
    );

    // --- traversal and absolute keys
    for bad in ["../escape", "/absolute", "a/../../b", "a\\b", "a//b"] {
        assert!(
            backend
                .put_stream(bad, cursor(b"x"), Some(1))
                .await
                .is_err(),
            "{name}: put accepted {bad:?}"
        );
        assert!(
            backend.head(bad).await.is_err(),
            "{name}: head accepted {bad:?}"
        );
        assert!(
            backend.delete(bad).await.is_err(),
            "{name}: delete accepted {bad:?}"
        );
    }

    // --- missing objects
    let missing = format!("{key_prefix}/missing");
    assert!(
        backend.head(&missing).await.expect("head").is_none(),
        "{name}: missing object reported present"
    );
    assert!(
        backend.get_stream(&missing, None).await.is_err(),
        "{name}: missing object readable"
    );
    backend
        .delete(&missing)
        .await
        .expect("delete missing is idempotent");

    // --- cleanup
    backend.delete(&key).await.expect("cleanup delete");
    assert!(
        backend.head(&key).await.expect("head").is_none(),
        "{name}: object still present after delete"
    );
}

fn cursor(data: &[u8]) -> BlobReader {
    Box::pin(std::io::Cursor::new(data.to_vec()))
}

fn digests(data: &[u8]) -> (String, String) {
    (
        blake3::hash(data).to_hex().to_string(),
        hex::encode(sha2::Sha256::digest(data)),
    )
}

fn hash_pattern(size: u64, seed: u8) -> (String, String) {
    let mut hasher = DualHasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut offset = 0u64;
    while offset < size {
        let n = usize::try_from((size - offset).min(buffer.len() as u64)).unwrap_or(buffer.len());
        for (index, byte) in buffer[..n].iter_mut().enumerate() {
            *byte = pattern_byte(offset + index as u64, seed);
        }
        hasher.update(&buffer[..n]);
        offset += n as u64;
    }
    let digests = hasher.finish();
    (digests.blake3_hex, digests.sha256_hex)
}
