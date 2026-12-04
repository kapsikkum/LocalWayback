//! Test support: backend conformance suite, in-memory fake, fault injection and
//! a ready-to-use SQLite/storage harness.

pub mod conformance;
pub mod fake;
pub mod fault;
pub mod harness;

pub use conformance::backend_conformance_suite;
pub use fake::InMemoryBackend;
pub use fault::FaultyBackend;
pub use harness::{
    PatternReader, TestEnv, drain_counted, pattern_byte, pattern_digests, router_with_backends,
    test_env, test_env_with,
};
