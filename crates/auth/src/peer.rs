//! Client address injected by the HTTP accept loop.
//!
//! The server speaks HTTP directly over hyper, so axum's `ConnectInfo` is not
//! populated. The accept loop inserts this extension on each request instead.

use std::net::IpAddr;

#[derive(Debug, Clone, Copy)]
pub struct PeerAddr(pub IpAddr);
