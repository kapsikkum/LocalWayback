//! Job registration for export builds.

use std::sync::Arc;

use localwayback_core::jobs::JobRegistry;

use crate::service::{ExportBuildHandler, ExportService};

pub fn register_export_jobs(registry: &mut JobRegistry, service: Arc<ExportService>) {
    registry.insert(ExportBuildHandler::new(service));
}
