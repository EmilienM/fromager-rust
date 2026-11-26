//! Core library for fromage-rust: config, graph, plan, and build scheduling.

pub mod config;
pub mod index;
pub mod requirements;

/// Placeholder until the first real module lands; removed in M0.
pub fn hello() -> &'static str {
    "hello from fromage-core"
}
