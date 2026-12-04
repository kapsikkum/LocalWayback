//! Splitting a blob into equal shards and putting the bytes back together.
//!
//! PAR2-style parity needs every shard to be the same length. The last data
//! shard is therefore zero-padded up to the chunk size; `total_bytes` in
//! `parity_sets` records the original length so assembly trims the padding.

/// Equal chunk size for a blob of `size` bytes split into `data_shards`.
///
/// Returns `None` for an empty blob or a zero shard count.
pub fn chunk_size(size: u64, data_shards: usize) -> Option<u64> {
    if size == 0 || data_shards == 0 {
        return None;
    }
    Some(size.div_ceil(data_shards as u64))
}

/// Split `data` into exactly `data_shards` shards of `chunk` bytes. The final
/// shard is zero-padded when `data` does not fill it.
pub fn split(data: &[u8], data_shards: usize, chunk: usize) -> Vec<Vec<u8>> {
    let mut shards = Vec::with_capacity(data_shards);
    for index in 0..data_shards {
        let start = index.saturating_mul(chunk);
        let mut shard = vec![0u8; chunk];
        if start < data.len() {
            let end = start.saturating_add(chunk).min(data.len());
            shard[..end - start].copy_from_slice(&data[start..end]);
        }
        shards.push(shard);
    }
    shards
}

/// Concatenate data shards and trim to the original length. Missing shards
/// cannot be skipped silently, so the caller must supply every data shard.
pub fn assemble(shards: &[Vec<u8>], total_bytes: u64) -> Vec<u8> {
    let chunk = shards.first().map_or(0, Vec::len);
    let mut out = Vec::with_capacity(shards.len().saturating_mul(chunk));
    for shard in shards {
        out.extend_from_slice(shard);
    }
    let total = usize::try_from(total_bytes)
        .unwrap_or(out.len())
        .min(out.len());
    out.truncate(total);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_size_rounds_up() {
        assert_eq!(chunk_size(0, 8), None);
        assert_eq!(chunk_size(64, 0), None);
        assert_eq!(chunk_size(64, 8), Some(8));
        assert_eq!(chunk_size(65, 8), Some(9));
        assert_eq!(chunk_size(1, 8), Some(1));
    }

    #[test]
    fn split_pads_the_last_shard_and_assembles_back() {
        let data: Vec<u8> = (0..10).collect();
        let shards = split(&data, 3, 4);
        assert_eq!(shards.len(), 3);
        assert_eq!(shards[0], vec![0, 1, 2, 3]);
        assert_eq!(shards[1], vec![4, 5, 6, 7]);
        // 8 and 9 then two zero bytes of padding.
        assert_eq!(shards[2], vec![8, 9, 0, 0]);
        assert!(shards.iter().all(|shard| shard.len() == 4));
        assert_eq!(assemble(&shards, data.len() as u64), data);
    }

    #[test]
    fn exact_multiple_has_no_padding() {
        let data = vec![7u8; 12];
        let shards = split(&data, 3, 4);
        assert!(shards.iter().all(|shard| shard == &vec![7u8; 4]));
        assert_eq!(assemble(&shards, 12), data);
    }

    #[test]
    fn single_shard_is_the_whole_blob() {
        let data = vec![1u8, 2, 3];
        let shards = split(&data, 1, 3);
        assert_eq!(shards, vec![data.clone()]);
        assert_eq!(assemble(&shards, 3), data);
    }

    #[test]
    fn assemble_trims_to_the_original_length() {
        let shards = vec![vec![1u8, 2, 3, 4], vec![5u8, 6, 0, 0]];
        assert_eq!(assemble(&shards, 6), vec![1, 2, 3, 4, 5, 6]);
        // A bogus short total simply returns everything; it never panics.
        assert_eq!(assemble(&shards, 99).len(), 8);
    }
}
