//! Minimal BEP 5 UDP node: bounded outstanding queries, a persistent node id,
//! and an address-bound announce token. It observes; it never fetches payloads.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use localwayback_core::config::TorrentsConfig;
use localwayback_core::ids::now_ms;
use rand::RngCore;
use sqlx::SqlitePool;
use tokio::net::UdpSocket;
use tokio::sync::{Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bencode;
use crate::dht::codec;
use crate::dht::repo;
use crate::error::{Result, TorrentError};

pub struct DhtNode {
    socket: Arc<UdpSocket>,
    node_id: [u8; 20],
    node_id_hex: String,
    pool: SqlitePool,
    timeout: Duration,
    pending: Arc<Mutex<HashMap<Vec<u8>, oneshot::Sender<bencode::Value>>>>,
    outstanding: Arc<Semaphore>,
    secret: [u8; 16],
    shutdown: CancellationToken,
    bucket_size: usize,
}

impl DhtNode {
    pub async fn bind(
        config: &TorrentsConfig,
        pool: SqlitePool,
        node_id_hex: &str,
    ) -> Result<Arc<Self>> {
        let node_id = codec::id_from_hex(node_id_hex)
            .ok_or_else(|| TorrentError::Internal("invalid dht_node_id".to_string()))?;
        let socket = UdpSocket::bind(("0.0.0.0", config.listen_port))
            .await
            .map_err(|err| TorrentError::Remote(format!("could not bind DHT UDP socket: {err}")))?;
        let socket = Arc::new(socket);
        let mut secret = [0u8; 16];
        rand::rng().fill_bytes(&mut secret);
        let node = Arc::new(Self {
            socket: socket.clone(),
            node_id,
            node_id_hex: node_id_hex.to_string(),
            pool,
            timeout: Duration::from_millis(config.query_timeout_ms),
            pending: Arc::new(Mutex::new(HashMap::new())),
            outstanding: Arc::new(Semaphore::new(config.max_outstanding_queries.max(1))),
            secret,
            shutdown: CancellationToken::new(),
            bucket_size: config.node_bucket_size.max(1),
        });
        let weak = Arc::downgrade(&node);
        let shutdown = node.shutdown.clone();
        tokio::spawn(async move {
            loop {
                let Some(node) = weak.upgrade() else {
                    break;
                };
                let result = tokio::select! {
                    _ = shutdown.cancelled() => break,
                    result = node.receive_one() => result,
                };
                if let Err(err) = result {
                    debug!(error = %err, "DHT receive loop error");
                }
            }
        });
        Ok(node)
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.socket.local_addr().ok()
    }

    pub fn node_id_hex(&self) -> &str {
        &self.node_id_hex
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub async fn ping(&self, addr: &str) -> Result<bencode::Value> {
        self.query(
            addr,
            "ping",
            vec![("id", codec::bytes(self.node_id.to_vec()))],
        )
        .await
    }

    pub async fn find_node(&self, addr: &str, target: &[u8; 20]) -> Result<bencode::Value> {
        self.query(
            addr,
            "find_node",
            vec![
                ("id", codec::bytes(self.node_id.to_vec())),
                ("target", codec::bytes(target.to_vec())),
            ],
        )
        .await
    }

    pub async fn get_peers(&self, addr: &str, info_hash: &str) -> Result<bencode::Value> {
        let hash = codec::id_from_hex(info_hash)
            .ok_or_else(|| TorrentError::Invalid("infohash is not 40 hex".to_string()))?;
        self.query(
            addr,
            "get_peers",
            vec![
                ("id", codec::bytes(self.node_id.to_vec())),
                ("info_hash", codec::bytes(hash.to_vec())),
            ],
        )
        .await
    }

    async fn query(
        &self,
        addr: &str,
        name: &str,
        args: Vec<(&str, bencode::Value)>,
    ) -> Result<bencode::Value> {
        let _permit = self
            .outstanding
            .acquire()
            .await
            .map_err(|_| TorrentError::Internal("DHT query semaphore closed".to_string()))?;
        let tx = codec::transaction_id();
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("DHT pending lock")
            .insert(tx.clone(), sender);
        let packet = bencode::encode(&codec::query(&tx, name, args));
        let sent = tokio::time::timeout(self.timeout, self.socket.send_to(&packet, addr)).await;
        match sent {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                self.pending.lock().expect("DHT pending lock").remove(&tx);
                return Err(TorrentError::Remote(format!(
                    "DHT send to {addr} failed: {err}"
                )));
            }
            Err(_) => {
                self.pending.lock().expect("DHT pending lock").remove(&tx);
                return Err(TorrentError::Remote(format!(
                    "DHT send to {addr} timed out"
                )));
            }
        }
        let response = tokio::time::timeout(self.timeout, receiver).await;
        self.pending.lock().expect("DHT pending lock").remove(&tx);
        match response {
            Ok(Ok(response)) => {
                if codec::get_str(&response, "y") == Some("e") {
                    return Err(TorrentError::Remote(format!(
                        "DHT error from {addr}: {}",
                        response
                            .get("e")
                            .map(|value| format!("{value:?}"))
                            .unwrap_or_default()
                    )));
                }
                Ok(response)
            }
            Ok(Err(_)) => Err(TorrentError::Remote(format!(
                "DHT response from {addr} was dropped"
            ))),
            Err(_) => Err(TorrentError::Remote(format!(
                "DHT query to {addr} timed out"
            ))),
        }
    }

    async fn receive_one(&self) -> Result<()> {
        let mut buffer = vec![0u8; 65_535];
        let (size, source) = self
            .socket
            .recv_from(&mut buffer)
            .await
            .map_err(|err| TorrentError::Remote(format!("DHT recv failed: {err}")))?;
        let Ok(message) = codec::parse_message(&buffer[..size]) else {
            return Ok(());
        };
        let Some(tx) = codec::get_bytes(&message, "t").map(|bytes| bytes.to_vec()) else {
            return Ok(());
        };
        match codec::get_str(&message, "y") {
            Some("r") | Some("e") => {
                if let Some(sender) = self.pending.lock().expect("DHT pending lock").remove(&tx) {
                    let _ = sender.send(message);
                }
            }
            Some("q") => self.handle_query(&message, &tx, source).await?,
            _ => {}
        }
        Ok(())
    }

    async fn handle_query(
        &self,
        message: &bencode::Value,
        tx: &[u8],
        source: SocketAddr,
    ) -> Result<()> {
        let args = message.get("a");
        let node_id = args
            .and_then(|args| codec::get_bytes(args, "id"))
            .and_then(|bytes| <[u8; 20]>::try_from(bytes).ok())
            .map(hex::encode);
        if let Some(node_id) = &node_id {
            let bucket = codec::bucket_index(
                &self.node_id,
                &codec::id_from_hex(node_id).unwrap_or([0; 20]),
            );
            if let Err(err) = repo::store_node(
                &self.pool,
                node_id,
                &source.to_string(),
                bucket,
                self.bucket_size,
                now_ms(),
            )
            .await
            {
                warn!(error = %err, "could not store DHT querying node");
            }
        }
        let query = codec::get_str(message, "q").unwrap_or_default();
        let response = match query {
            "ping" => Some(codec::response(tx, &self.node_id, Vec::new())),
            "find_node" => {
                let nodes = repo::random_nodes(&self.pool, 8).await.unwrap_or_default();
                let compact = nodes
                    .iter()
                    .map(|node| (node.id.clone(), node.addr.clone()))
                    .collect::<Vec<_>>();
                Some(codec::response(
                    tx,
                    &self.node_id,
                    vec![("nodes", codec::bytes(codec::compact_nodes(&compact)))],
                ))
            }
            "get_peers" => {
                let info_hash = args
                    .and_then(|args| codec::get_bytes(args, "info_hash"))
                    .map(hex::encode)
                    .unwrap_or_default();
                if !info_hash.is_empty() {
                    let _ = repo::record_observation(
                        &self.pool,
                        &info_hash,
                        node_id.as_deref().unwrap_or(""),
                        &source.to_string(),
                        "get_peers",
                        now_ms(),
                    )
                    .await;
                }
                let token = codec::announce_token(&self.secret, source, unix_seconds());
                let nodes = repo::random_nodes(&self.pool, 8).await.unwrap_or_default();
                let compact = nodes
                    .iter()
                    .map(|node| (node.id.clone(), node.addr.clone()))
                    .collect::<Vec<_>>();
                Some(codec::response(
                    tx,
                    &self.node_id,
                    vec![
                        ("token", codec::bytes(token)),
                        ("nodes", codec::bytes(codec::compact_nodes(&compact))),
                    ],
                ))
            }
            "announce_peer" => {
                let info_hash = args
                    .and_then(|args| codec::get_bytes(args, "info_hash"))
                    .map(hex::encode)
                    .unwrap_or_default();
                let token: &[u8] = args
                    .and_then(|args| codec::get_bytes(args, "token"))
                    .unwrap_or(&[]);
                if !codec::check_announce_token(&self.secret, source, token, unix_seconds()) {
                    Some(codec::krpc_error(tx, 203, "invalid announce token"))
                } else if info_hash.is_empty() {
                    Some(codec::krpc_error(tx, 203, "missing info_hash"))
                } else {
                    let port = args
                        .and_then(|args| codec::get_int(args, "port"))
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| *port > 0)
                        .unwrap_or(source.port());
                    let peer = SocketAddr::new(source.ip(), port);
                    let _ = repo::record_observation(
                        &self.pool,
                        &info_hash,
                        node_id.as_deref().unwrap_or(""),
                        &peer.to_string(),
                        "announce_peer",
                        now_ms(),
                    )
                    .await;
                    Some(codec::response(tx, &self.node_id, Vec::new()))
                }
            }
            _ => Some(codec::krpc_error(tx, 204, "method unknown")),
        };
        if let Some(response) = response {
            let packet = bencode::encode(&response);
            let _ = self.socket.send_to(&packet, source).await;
        }
        Ok(())
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
