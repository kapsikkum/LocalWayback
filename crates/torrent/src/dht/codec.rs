//! KRPC (BEP 5) and BEP 9/10 wire helpers.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rand::RngCore;
use sha2::Digest;

use crate::bencode::Value;
use crate::error::{Result, TorrentError};

pub fn bytes(value: impl Into<Vec<u8>>) -> Value {
    Value::Bytes(value.into())
}

pub fn int(value: i64) -> Value {
    Value::Int(value)
}

pub fn dict(entries: Vec<(&str, Value)>) -> Value {
    Value::Dict(
        entries
            .into_iter()
            .map(|(key, value)| (key.as_bytes().to_vec(), value))
            .collect(),
    )
}

pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key)
}

pub fn get_bytes<'a>(value: &'a Value, key: &str) -> Option<&'a [u8]> {
    value.get(key)?.as_bytes()
}

pub fn get_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    std::str::from_utf8(get_bytes(value, key)?).ok()
}

pub fn get_int(value: &Value, key: &str) -> Option<i64> {
    value.get(key)?.as_int()
}

pub fn transaction_id() -> Vec<u8> {
    let mut id = vec![0u8; 4];
    rand::rng().fill_bytes(&mut id);
    id
}

pub fn random_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    rand::rng().fill_bytes(&mut id);
    id
}

pub fn random_id_hex() -> String {
    hex::encode(random_id())
}

pub fn id_from_hex(value: &str) -> Option<[u8; 20]> {
    let bytes = hex::decode(value.trim()).ok()?;
    bytes.try_into().ok()
}

pub fn short_hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// Approximate Kademlia bucket: the leading zero bits of the XOR distance.
pub fn bucket_index(left: &[u8; 20], right: &[u8; 20]) -> i64 {
    for (index, (left, right)) in left.iter().zip(right.iter()).enumerate() {
        let xor = left ^ right;
        if xor != 0 {
            return i64::try_from(index * 8 + xor.leading_zeros() as usize).unwrap_or(159);
        }
    }
    159
}

pub fn parse_compact_nodes(bytes: &[u8]) -> Vec<(String, String)> {
    let mut nodes = Vec::new();
    for chunk in bytes.as_chunks::<26>().0 {
        let id = hex::encode(&chunk[..20]);
        let ip = Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]);
        let port = u16::from_be_bytes([chunk[24], chunk[25]]);
        if port != 0 {
            nodes.push((id, format!("{ip}:{port}")));
        }
    }
    nodes
}

pub fn compact_nodes(nodes: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nodes.len() * 26);
    for (id, addr) in nodes {
        let Some(id) = id_from_hex(id) else {
            continue;
        };
        let Ok(addr) = addr.parse::<SocketAddr>() else {
            continue;
        };
        let IpAddr::V4(ip) = addr.ip() else {
            continue;
        };
        out.extend_from_slice(&id);
        out.extend_from_slice(&ip.octets());
        out.extend_from_slice(&addr.port().to_be_bytes());
    }
    out
}

pub fn parse_compact_peers(value: &Value) -> Vec<String> {
    let mut entries: Vec<&[u8]> = Vec::new();
    if let Some(bytes) = value.as_bytes() {
        entries.push(bytes);
    } else if let Some(list) = value.as_list() {
        for item in list {
            if let Some(bytes) = item.as_bytes() {
                entries.push(bytes);
            }
        }
    }
    let mut peers = Vec::new();
    for bytes in entries {
        for chunk in bytes.as_chunks::<6>().0 {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            if port != 0 {
                peers.push(format!("{ip}:{port}"));
            }
        }
    }
    peers
}

/// Address-bound token for announce_peer validation. Rotating windows mean a
/// token is only useful briefly and cannot be replayed from another address.
pub fn announce_token(secret: &[u8; 16], addr: SocketAddr, window: u64) -> Vec<u8> {
    let mut hasher = sha1::Sha1::new();
    hasher.update(secret);
    match addr.ip() {
        IpAddr::V4(ip) => hasher.update(ip.octets()),
        IpAddr::V6(ip) => hasher.update(ip.octets()),
    }
    hasher.update(window.to_be_bytes());
    hasher.finalize()[..8].to_vec()
}

pub fn check_announce_token(
    secret: &[u8; 16],
    addr: SocketAddr,
    token: &[u8],
    now_secs: u64,
) -> bool {
    if token.len() != 8 {
        return false;
    }
    let window = now_secs / 3600;
    token == announce_token(secret, addr, window).as_slice()
        || (window > 0 && token == announce_token(secret, addr, window - 1).as_slice())
}

pub fn query(tx: &[u8], name: &str, args: Vec<(&str, Value)>) -> Value {
    let mut entries = vec![
        ("t", bytes(tx.to_vec())),
        ("y", bytes(b"q".to_vec())),
        ("q", bytes(name.as_bytes().to_vec())),
    ];
    entries.push(("a", dict(args)));
    dict(entries)
}

pub fn response(tx: &[u8], id: &[u8; 20], mut fields: Vec<(&str, Value)>) -> Value {
    fields.push(("id", bytes(id.to_vec())));
    dict(vec![
        ("t", bytes(tx.to_vec())),
        ("y", bytes(b"r".to_vec())),
        ("r", dict(fields)),
    ])
}

pub fn krpc_error(tx: &[u8], code: i64, message: &str) -> Value {
    dict(vec![
        ("t", bytes(tx.to_vec())),
        ("y", bytes(b"e".to_vec())),
        (
            "e",
            Value::List(vec![int(code), bytes(message.as_bytes().to_vec())]),
        ),
    ])
}

pub fn parse_message(bytes: &[u8]) -> Result<Value> {
    let (value, used) = crate::bencode::parse_prefix(bytes)?;
    if used != bytes.len() {
        return Err(TorrentError::Invalid(
            "trailing bytes in KRPC datagram".to_string(),
        ));
    }
    if value.as_dict().is_none() {
        return Err(TorrentError::Invalid(
            "KRPC message is not a dictionary".to_string(),
        ));
    }
    Ok(value)
}
