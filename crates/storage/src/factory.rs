//! Backend construction from tier configuration.

use std::sync::Arc;

use localwayback_core::config::TierConfig;

use crate::backend::StorageBackend;
use crate::error::{Result, StorageError};
use crate::local::LocalFsBackend;
#[cfg(feature = "s3")]
use crate::s3::S3Backend;

pub struct BackendFactory;

impl BackendFactory {
    /// Build the backend declared by `tier.backend`.
    pub fn build(tier: &TierConfig) -> Result<Arc<dyn StorageBackend>> {
        match tier.backend.as_str() {
            "local" => {
                let root = tier.root.as_ref().ok_or_else(|| {
                    StorageError::Config(format!("tier {} has no root", tier.name))
                })?;
                let backend = LocalFsBackend::new(tier.name.clone(), root)?;
                Ok(Arc::new(backend))
            }
            "s3" => {
                #[cfg(feature = "s3")]
                {
                    let backend = S3Backend::from_config(tier)?;
                    Ok(Arc::new(backend))
                }
                #[cfg(not(feature = "s3"))]
                {
                    Err(StorageError::Config(format!(
                        "tier {} requires the s3 backend, but this build was compiled \
                         without the `s3` feature",
                        tier.name
                    )))
                }
            }
            other => Err(StorageError::Config(format!(
                "tier {} has unknown backend type {other:?}",
                tier.name
            ))),
        }
    }
}
