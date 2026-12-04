//! Fixture areas.
//!
//! `core` is owned by the reader worker. `admin` and `content` are owned by the
//! other two workers; the placeholder files here exist only so the standalone
//! preview compiles, and are replaced wholesale at merge.

pub mod admin;
pub mod content;
pub mod core;
