//! Consent gate for torrent and DHT activity.
//!
//! `[torrents] enabled` is only a request. Effective support also needs a row
//! in `schema_meta`, recorded after the operator sees the legal warning. This
//! makes copying a config file insufficient to enable swarm indexing.

use localwayback_core::config::Config;
use localwayback_core::ids::now_ms;
use localwayback_core::repos::audit;
use serde::Serialize;
use sqlx::AnyPool;

use crate::error::{Result, TorrentError};

pub const TORRENTS_ACK_AT: &str = "torrents.acknowledged_at";
pub const TORRENTS_ACK_BY: &str = "torrents.acknowledged_by";
pub const DHT_ACK_AT: &str = "dht.acknowledged_at";
pub const DHT_ACK_BY: &str = "dht.acknowledged_by";

#[derive(Debug, Clone, Default, Serialize)]
pub struct TorrentsStatus {
    pub configured: bool,
    pub acknowledged_at: Option<i64>,
    pub acknowledged_by: Option<String>,
    pub effective: bool,
    pub dht_configured: bool,
    pub dht_acknowledged_at: Option<i64>,
    pub dht_acknowledged_by: Option<String>,
    pub dht_effective: bool,
}

impl TorrentsStatus {
    pub fn dht_ready_for_ack(&self) -> bool {
        self.acknowledged_at.is_some()
    }
}

pub async fn status(pool: &AnyPool, config: &Config) -> Result<TorrentsStatus> {
    let acknowledged_at = meta_i64(pool, TORRENTS_ACK_AT).await?;
    let acknowledged_by = meta_string(pool, TORRENTS_ACK_BY).await?;
    let dht_acknowledged_at = meta_i64(pool, DHT_ACK_AT).await?;
    let dht_acknowledged_by = meta_string(pool, DHT_ACK_BY).await?;
    let effective = config.torrents.enabled && acknowledged_at.is_some();
    let dht_effective = effective && config.torrents.dht_enabled && dht_acknowledged_at.is_some();
    Ok(TorrentsStatus {
        configured: config.torrents.enabled,
        acknowledged_at,
        acknowledged_by,
        effective,
        dht_configured: config.torrents.dht_enabled,
        dht_acknowledged_at,
        dht_acknowledged_by,
        dht_effective,
    })
}

pub async fn effective_torrents(pool: &AnyPool, config: &Config) -> bool {
    if !config.torrents.enabled {
        return false;
    }
    status(pool, config)
        .await
        .map(|status| status.effective)
        .unwrap_or(false)
}

pub async fn effective_dht(pool: &AnyPool, config: &Config) -> bool {
    if !config.torrents.enabled || !config.torrents.dht_enabled {
        return false;
    }
    status(pool, config)
        .await
        .map(|status| status.dht_effective)
        .unwrap_or(false)
}

pub async fn acknowledge_torrents(pool: &AnyPool, actor: &str) -> Result<i64> {
    acknowledge(pool, actor, TORRENTS_ACK_AT, TORRENTS_ACK_BY, "torrents").await?;
    let at = meta_i64(pool, TORRENTS_ACK_AT)
        .await?
        .ok_or_else(|| TorrentError::Internal("torrent acknowledgement did not persist".into()))?;
    Ok(at)
}

pub async fn acknowledge_dht(pool: &AnyPool, actor: &str) -> Result<i64> {
    if meta_i64(pool, TORRENTS_ACK_AT).await?.is_none() {
        return Err(TorrentError::Invalid(
            "DHT cannot be acknowledged before the torrent legal warning is accepted".to_string(),
        ));
    }
    acknowledge(pool, actor, DHT_ACK_AT, DHT_ACK_BY, "dht").await?;
    let at = meta_i64(pool, DHT_ACK_AT)
        .await?
        .ok_or_else(|| TorrentError::Internal("DHT acknowledgement did not persist".into()))?;
    Ok(at)
}

async fn acknowledge(
    pool: &AnyPool,
    actor: &str,
    at_key: &str,
    by_key: &str,
    target: &str,
) -> Result<()> {
    let actor = actor.trim();
    if actor.is_empty() || actor.len() > 200 {
        return Err(TorrentError::Invalid(
            "acknowledgement actor must be 1..=200 characters".to_string(),
        ));
    }
    let now = now_ms();
    localwayback_core::db::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(at_key)
    .bind(now.to_string())
    .execute(pool)
    .await?;
    localwayback_core::db::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind(by_key)
    .bind(actor)
    .execute(pool)
    .await?;
    audit::append(
        pool,
        actor,
        &format!("torrents.acknowledge.{target}"),
        Some("instance"),
        Some(target),
        Some(&serde_json::json!({"acknowledged_at": now}).to_string()),
        None,
    )
    .await?;
    Ok(())
}

/// Log the single startup warning required when config asks for torrents but
/// the database has no acknowledgement.
pub async fn warn_if_unacknowledged(pool: &AnyPool, config: &Config) {
    if !config.torrents.enabled {
        return;
    }
    match meta_i64(pool, TORRENTS_ACK_AT).await {
        Ok(Some(_)) => {}
        Ok(None) => tracing::warn!(
            "torrents.enabled = true but schema_meta has no torrents.acknowledged_at; \
             torrent support remains OFF. Review the warning at /setup/torrents and run \
             `localwayback setup torrents --accept-risk` (or POST /setup/torrents)."
        ),
        Err(err) => tracing::warn!(
            error = %err,
            "could not read the torrent acknowledgement; torrent support remains OFF"
        ),
    }
}

async fn meta_i64(pool: &AnyPool, key: &str) -> Result<Option<i64>> {
    let value: Option<String> =
        localwayback_core::db::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    Ok(value.and_then(|value| value.parse::<i64>().ok()))
}

async fn meta_string(pool: &AnyPool, key: &str) -> Result<Option<String>> {
    let value: Option<String> =
        localwayback_core::db::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    Ok(value)
}

pub const WARNING: &str = "Torrent activity can be illegal depending on where you are and what you archive. The authors of LocalWayback do not condone piracy. Only archive material you have the right to keep. Enabling this makes your instance participate in BitTorrent indexing (and, if you also enable DHT, in swarm observation).";
