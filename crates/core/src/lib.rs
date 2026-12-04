//! LocalWayback core: errors, configuration, domain types, database access,
//! repositories, job queue and policy hooks.

pub mod access;
pub mod config;
pub mod db;
pub mod domain;
pub mod error;
pub mod ids;
pub mod jobs;
pub mod policy;
pub mod repos;
pub mod search;

pub use access::Access;
pub use error::{CoreError, Result};
