//! Imperative shell: process, filesystem, network, and orchestration feeding `crate::core`.

pub(crate) mod cli;
pub(crate) mod error;
mod io;
mod local;
mod output;
pub(crate) mod pipeline;
mod remote;
#[cfg(test)]
mod testing;

pub use pipeline::ingest;
