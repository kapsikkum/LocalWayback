//! BEP 9 `ut_metadata` fetch over a BEP 10 extended handshake.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::bencode::{self, Value};
use crate::dht::codec;
use crate::error::{Result, TorrentError};
use crate::parse::MAX_TORRENT_BYTES;

const PROTOCOL: &[u8] = b"BitTorrent protocol";
const EXTENDED_ID: u8 = 20;
const OUR_UT_METADATA_ID: u8 = 1;
const PIECE_SIZE: usize = 16 * 1024;
const MAX_MESSAGE: usize = 4 * 1024 * 1024;

pub async fn fetch_info(peer: &str, info_hash: &[u8; 20], timeout: Duration) -> Result<Vec<u8>> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(peer))
        .await
        .map_err(|_| TorrentError::Remote(format!("BEP 9 connect to {peer} timed out")))?
        .map_err(|err| TorrentError::Remote(format!("BEP 9 connect to {peer}: {err}")))?;
    let _ = stream.set_nodelay(true);

    let peer_id = codec::random_id();
    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10; // BEP 10 extension protocol
    let mut handshake = Vec::with_capacity(68);
    handshake.push(PROTOCOL.len() as u8);
    handshake.extend_from_slice(PROTOCOL);
    handshake.extend_from_slice(&reserved);
    handshake.extend_from_slice(info_hash);
    handshake.extend_from_slice(&peer_id);
    write_all(&mut stream, &handshake, timeout, peer).await?;

    let mut reply = [0u8; 68];
    read_exact(&mut stream, &mut reply, timeout, peer).await?;
    if reply[0] as usize != PROTOCOL.len() || &reply[1..20] != PROTOCOL {
        return Err(TorrentError::Remote(format!(
            "BEP 9 peer {peer} sent a bad BitTorrent handshake"
        )));
    }
    if &reply[28..48] != info_hash {
        return Err(TorrentError::Remote(format!(
            "BEP 9 peer {peer} answered for a different info hash"
        )));
    }
    if reply[25] & 0x10 == 0 {
        return Err(TorrentError::Remote(format!(
            "BEP 9 peer {peer} does not support the extension protocol"
        )));
    }

    let hello = bencode::encode(&codec::dict(vec![
        (
            "m",
            codec::dict(vec![(
                "ut_metadata",
                codec::int(i64::from(OUR_UT_METADATA_ID)),
            )]),
        ),
        ("v", codec::bytes(b"LocalWayback".to_vec())),
    ]));
    send_extended(&mut stream, 0, &hello, timeout, peer).await?;

    let (remote_id, metadata_size) = read_handshake(&mut stream, timeout, peer).await?;
    if remote_id == 0 {
        return Err(TorrentError::Remote(format!(
            "BEP 9 peer {peer} did not advertise ut_metadata"
        )));
    }

    let mut total_size = metadata_size.unwrap_or(0);
    if total_size > MAX_TORRENT_BYTES {
        return Err(TorrentError::TooLarge);
    }
    let mut pieces: Vec<Option<Vec<u8>>> = Vec::new();
    let mut next_piece = 0usize;
    while total_size == 0
        || pieces.iter().filter(|piece| piece.is_some()).count() < piece_count(total_size)
    {
        if next_piece > 4096 {
            return Err(TorrentError::Remote(
                "BEP 9 metadata has too many pieces".to_string(),
            ));
        }
        request_piece(&mut stream, remote_id, next_piece, timeout, peer).await?;
        let (piece, data, reported_total) = read_piece(&mut stream, timeout, peer).await?;
        if total_size == 0 {
            total_size = reported_total;
            if total_size > MAX_TORRENT_BYTES {
                return Err(TorrentError::TooLarge);
            }
        }
        if piece > 4096 {
            return Err(TorrentError::Remote(
                "BEP 9 piece index is out of range".to_string(),
            ));
        }
        if pieces.len() <= piece {
            pieces.resize(piece + 1, None);
        }
        pieces[piece] = Some(data);
        next_piece = piece + 1;
    }

    let mut info = Vec::with_capacity(total_size);
    for (index, piece) in pieces.iter().enumerate() {
        let Some(piece) = piece else {
            return Err(TorrentError::Remote(format!(
                "BEP 9 metadata is missing piece {index}"
            )));
        };
        info.extend_from_slice(piece);
    }
    if info.len() != total_size {
        return Err(TorrentError::Remote(format!(
            "BEP 9 metadata is {} bytes, expected {total_size}",
            info.len()
        )));
    }
    Ok(info)
}

fn piece_count(size: usize) -> usize {
    size.div_ceil(PIECE_SIZE)
}

async fn read_handshake(
    stream: &mut TcpStream,
    timeout: Duration,
    peer: &str,
) -> Result<(u8, Option<usize>)> {
    loop {
        let (message_id, extended_id, payload) = read_message(stream, timeout, peer).await?;
        if message_id != EXTENDED_ID || extended_id != 0 {
            continue;
        }
        let (value, _) = bencode::parse_prefix(&payload)?;
        let Some(metadata_id) = value
            .get("m")
            .and_then(|m| m.get("ut_metadata"))
            .and_then(Value::as_int)
            .and_then(|id| u8::try_from(id).ok())
        else {
            return Ok((0, None));
        };
        let size = value
            .get("metadata_size")
            .and_then(Value::as_int)
            .and_then(|size| usize::try_from(size).ok());
        return Ok((metadata_id, size));
    }
}

async fn request_piece(
    stream: &mut TcpStream,
    remote_id: u8,
    piece: usize,
    timeout: Duration,
    peer: &str,
) -> Result<()> {
    let payload = bencode::encode(&codec::dict(vec![
        ("msg_type", codec::int(0)),
        (
            "piece",
            codec::int(i64::try_from(piece).unwrap_or(i64::MAX)),
        ),
    ]));
    send_extended(stream, remote_id, &payload, timeout, peer).await
}

async fn read_piece(
    stream: &mut TcpStream,
    timeout: Duration,
    peer: &str,
) -> Result<(usize, Vec<u8>, usize)> {
    loop {
        let (message_id, extended_id, payload) = read_message(stream, timeout, peer).await?;
        if message_id != EXTENDED_ID || extended_id != OUR_UT_METADATA_ID {
            continue;
        }
        let (value, used) = bencode::parse_prefix(&payload)?;
        let msg_type = value.get("msg_type").and_then(Value::as_int).unwrap_or(-1);
        if msg_type == 2 {
            return Err(TorrentError::Remote(format!(
                "BEP 9 peer {peer} rejected metadata piece"
            )));
        }
        if msg_type != 1 {
            continue;
        }
        let piece = value
            .get("piece")
            .and_then(Value::as_int)
            .and_then(|piece| usize::try_from(piece).ok())
            .ok_or_else(|| TorrentError::Remote("BEP 9 piece response has no index".to_string()))?;
        let total = value
            .get("total_size")
            .and_then(Value::as_int)
            .and_then(|size| usize::try_from(size).ok())
            .unwrap_or(0);
        let data = payload.get(used..).unwrap_or(&[]).to_vec();
        return Ok((piece, data, total));
    }
}

async fn send_extended(
    stream: &mut TcpStream,
    extended_id: u8,
    payload: &[u8],
    timeout: Duration,
    peer: &str,
) -> Result<()> {
    let length = u32::try_from(payload.len() + 2).map_err(|_| TorrentError::TooLarge)?;
    let mut message = Vec::with_capacity(payload.len() + 6);
    message.extend_from_slice(&length.to_be_bytes());
    message.push(EXTENDED_ID);
    message.push(extended_id);
    message.extend_from_slice(payload);
    write_all(stream, &message, timeout, peer).await
}

async fn read_message(
    stream: &mut TcpStream,
    timeout: Duration,
    peer: &str,
) -> Result<(u8, u8, Vec<u8>)> {
    let mut length = [0u8; 4];
    read_exact(stream, &mut length, timeout, peer).await?;
    let length = u32::from_be_bytes(length) as usize;
    if !(2..=MAX_MESSAGE).contains(&length) {
        return Err(TorrentError::Remote(format!(
            "BEP 9 peer {peer} sent an invalid message length {length}"
        )));
    }
    let mut body = vec![0u8; length];
    read_exact(stream, &mut body, timeout, peer).await?;
    Ok((body[0], body[1], body[2..].to_vec()))
}

async fn read_exact(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    timeout: Duration,
    peer: &str,
) -> Result<()> {
    tokio::time::timeout(timeout, stream.read_exact(buffer))
        .await
        .map_err(|_| TorrentError::Remote(format!("BEP 9 read from {peer} timed out")))?
        .map_err(|err| TorrentError::Remote(format!("BEP 9 read from {peer}: {err}")))?;
    Ok(())
}

async fn write_all(
    stream: &mut TcpStream,
    buffer: &[u8],
    timeout: Duration,
    peer: &str,
) -> Result<()> {
    tokio::time::timeout(timeout, stream.write_all(buffer))
        .await
        .map_err(|_| TorrentError::Remote(format!("BEP 9 write to {peer} timed out")))?
        .map_err(|err| TorrentError::Remote(format!("BEP 9 write to {peer}: {err}")))?;
    Ok(())
}
