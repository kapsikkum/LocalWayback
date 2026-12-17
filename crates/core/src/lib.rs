//! LocalWayback core: errors, configuration, domain types, database access,
//! repositories, job queue and policy hooks.

pub mod access;
pub mod config;
pub mod db;
pub mod domain;
pub mod error;
pub mod formats;
pub mod ids;
pub mod jobs;
pub mod notify;
pub mod policy;
pub mod repos;
pub mod retention;
pub mod search;
pub mod validation;

pub use access::Access;
pub use error::{CoreError, Result};
