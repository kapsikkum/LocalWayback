//! Minimal streaming tar writer for bag downloads and the CLI.
//!
//! Bags are directories on disk; the download endpoint (and
//! `localwayback export bagit`) serialises them as an uncompressed tar without
//! buffering file contents. Headers are deterministic (mtime 0, uid/gid 0).

use std::path::{Path, PathBuf};

use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::error::{ExportError, Result};

const BLOCK: usize = 512;
const COPY_CHUNK: usize = 64 * 1024;

/// Write every regular file under `root` as a ustar archive to `writer`.
///
/// Paths are relative to `root`, sorted lexicographically. Symlinks are
/// refused: an export bag never contains them.
pub async fn write_tar<W>(root: &Path, writer: &mut W) -> Result<u64>
where
    W: AsyncWrite + Unpin,
{
    let mut entries = Vec::new();
    collect(root, root, &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut written = 0u64;
    for (rel, path, size) in &entries {
        let header = header(rel, *size)?;
        writer.write_all(&header).await?;
        written = written.saturating_add(BLOCK as u64);

        let mut file = tokio::fs::File::open(path).await?;
        let mut buffer = vec![0u8; COPY_CHUNK];
        let mut copied = 0u64;
        loop {
            use tokio::io::AsyncReadExt;
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            writer.write_all(&buffer[..n]).await?;
            copied = copied.saturating_add(n as u64);
            written = written.saturating_add(n as u64);
        }
        if copied != *size {
            return Err(ExportError::Conflict(format!(
                "{} changed size during tar ({copied} != {size})",
                path.display()
            )));
        }
        let padding = (BLOCK - (*size as usize % BLOCK)) % BLOCK;
        if padding > 0 {
            writer.write_all(&vec![0u8; padding]).await?;
            written = written.saturating_add(padding as u64);
        }
    }
    writer.write_all(&vec![0u8; BLOCK * 2]).await?;
    writer.flush().await?;
    written = written.saturating_add((BLOCK * 2) as u64);
    Ok(written)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf, u64)>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(ExportError::InvalidInput(format!(
                "bag contains a symlink: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            collect(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| ExportError::InvalidInput("bag path escaped its root".to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path, meta.len()));
        }
    }
    Ok(())
}

fn header(path: &str, size: u64) -> Result<[u8; BLOCK]> {
    let (name, prefix) = split_path(path)?;
    let mut header = [0u8; BLOCK];
    put(&mut header[0..100], name.as_bytes())?;
    put(&mut header[100..108], b"0000644\0")?;
    put(&mut header[108..116], b"0000000\0")?;
    put(&mut header[116..124], b"0000000\0")?;
    let size_field = if size <= 0o77_777_777_777 {
        format!("{size:011o}\0").into_bytes()
    } else {
        // GNU base-256 encoding keeps archives portable for >8 GiB payloads.
        let mut field = [0u8; 12];
        field[0] = 0x80;
        field[4..12].copy_from_slice(&size.to_be_bytes());
        field.to_vec()
    };
    put(&mut header[124..136], &size_field)?;
    put(&mut header[136..148], b"00000000000\0")?;
    header[156] = b'0';
    put(&mut header[257..263], b"ustar\0")?;
    put(&mut header[263..265], b"00")?;
    put(&mut header[345..357], prefix.as_bytes())?;

    // Checksum: spaces while summing, then six octal digits, NUL, space.
    for byte in &mut header[148..156] {
        *byte = b' ';
    }
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    let checksum = format!("{sum:06o}\0 ");
    put(&mut header[148..156], checksum.as_bytes())?;
    Ok(header)
}

/// Split a path into ustar name and prefix fields.
fn split_path(path: &str) -> Result<(String, String)> {
    if path.len() <= 100 {
        return Ok((path.to_string(), String::new()));
    }
    // Prefer a split at a slash so name <= 100 and prefix <= 155.
    let bytes = path.as_bytes();
    let mut split = None;
    for index in (1..bytes.len()).rev() {
        if bytes[index] == b'/' && path.len() - index - 1 <= 100 && index <= 155 {
            split = Some(index);
            break;
        }
    }
    let Some(index) = split else {
        return Err(ExportError::InvalidInput(format!(
            "path too long for a tar header: {path}"
        )));
    };
    Ok((path[index + 1..].to_string(), path[..index].to_string()))
}

fn put(field: &mut [u8], value: &[u8]) -> Result<()> {
    if value.len() > field.len() {
        return Err(ExportError::InvalidInput(
            "tar header field overflow".to_string(),
        ));
    }
    field[..value.len()].copy_from_slice(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_valid_ustar() {
        let header = header("data/items/x/a.txt", 5).expect("header");
        assert_eq!(&header[0..14], b"data/items/x/a");
        assert_eq!(header[156], b'0');
        assert_eq!(&header[257..262], b"ustar");
        let expected: u32 = header
            .iter()
            .enumerate()
            .map(|(index, byte)| {
                if (148..156).contains(&index) {
                    u32::from(b' ')
                } else {
                    u32::from(*byte)
                }
            })
            .sum();
        let checksum = std::str::from_utf8(&header[148..154]).expect("ascii");
        assert_eq!(checksum, format!("{expected:06o}"));
    }

    #[test]
    fn long_paths_split_at_a_slash() {
        let path = format!("data/items/{}/{}", "a".repeat(60), "b".repeat(90));
        let (name, prefix) = split_path(&path).expect("split");
        assert!(name.len() <= 100);
        assert!(prefix.len() <= 155);
        assert_eq!(format!("{prefix}/{name}"), path);
    }
}
