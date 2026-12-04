//! Policy hooks.
//!
//! Phase 1 only needs the extension point: placement is driven by
//! `[[storage.placement]]` rules in configuration, and item-level policy
//! (`collections.rules_json`) arrives with ingest in Phase 2. Hooks are kept
//! intentionally small so they can be wired to configuration without a
//! rewrite.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::{MediaKind, Origin};
use crate::error::Result;

/// Facts a policy hook may inspect.
#[derive(Debug, Clone)]
pub struct PolicyContext {
    pub blob_hash: Option<String>,
    pub size_bytes: u64,
    pub media_kind: MediaKind,
    pub origin: Origin,
    pub collection: Option<String>,
}

/// Decisions a hook can contribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyAction {
    /// Select a named placement rule.
    UsePlacement(String),
    /// Pin the resulting item (protects it from eviction).
    Pin,
    /// Do not archive this input.
    Skip { reason: String },
    /// Apply a `namespace:value` tag.
    Tag(String),
}

/// A policy extension point (§17).
#[async_trait]
pub trait PolicyHook: Send + Sync {
    fn name(&self) -> &'static str;
    async fn evaluate(&self, ctx: &PolicyContext) -> Result<Vec<PolicyAction>>;
}

/// Ordered registry; hooks run in registration order and their actions are
/// concatenated. Nothing in Phase 1 registers a hook, so the default decision
/// is "use the default placement rule".
#[derive(Default)]
pub struct PolicyRegistry {
    hooks: Vec<Arc<dyn PolicyHook>>,
}

impl PolicyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, hook: Arc<dyn PolicyHook>) {
        self.hooks.push(hook);
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.hooks.iter().map(|hook| hook.name()).collect()
    }

    pub async fn evaluate(&self, ctx: &PolicyContext) -> Result<Vec<PolicyAction>> {
        let mut actions = Vec::new();
        for hook in &self.hooks {
            actions.extend(hook.evaluate(ctx).await?);
        }
        Ok(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PinLarge;

    #[async_trait]
    impl PolicyHook for PinLarge {
        fn name(&self) -> &'static str {
            "pin_large"
        }

        async fn evaluate(&self, ctx: &PolicyContext) -> Result<Vec<PolicyAction>> {
            if ctx.size_bytes > 1_000 {
                Ok(vec![PolicyAction::Pin])
            } else {
                Ok(Vec::new())
            }
        }
    }

    #[tokio::test]
    async fn hooks_run_in_order() {
        let mut registry = PolicyRegistry::new();
        registry.register(Arc::new(PinLarge));
        assert_eq!(registry.names(), vec!["pin_large"]);
        let ctx = PolicyContext {
            blob_hash: None,
            size_bytes: 2_000,
            media_kind: MediaKind::Other,
            origin: Origin::Upload,
            collection: None,
        };
        assert_eq!(
            registry.evaluate(&ctx).await.expect("policy"),
            vec![PolicyAction::Pin]
        );
    }
}
