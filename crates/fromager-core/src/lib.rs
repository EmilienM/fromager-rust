//! Core library for fromage-rust: config, graph, plan, build scheduling, and
//! artifact collection.

pub mod artifact;
pub mod build;
pub mod config;
pub mod constraints;
pub mod cooldown;
pub mod elfdeps;
pub mod finish;
pub mod fndcompat;
pub mod git;
pub mod graph;
pub mod index;
pub mod migrate;
pub mod netrc;
pub mod patchops;
pub mod plan;
pub mod prepare;
pub mod provenance;
pub mod pytarget;
pub mod requirements;
pub mod sbom;
mod scheduler;
pub mod source;
pub mod tag;
pub mod unpack;
pub(crate) mod uv;
pub mod vendor;
pub mod wheel;

/// `User-Agent` sent with every outbound HTTP request.
///
/// The GitHub API rejects a request that carries no `User-Agent`, so artifact
/// downloads, tag listing, and index requests all identify the same client.
pub(crate) const USER_AGENT: &str = concat!("fromager/", env!("CARGO_PKG_VERSION"));
