//! gg-core: Core library for git-gud (gg) stacked-diffs CLI tool.
//!
//! This crate contains all the business logic for git-gud operations,
//! separated from the CLI and MCP server entry points.

pub mod change_point;
pub mod commands;
pub mod config;
pub mod context;
pub mod direct_merge;
mod durable;
pub mod error;
pub mod executor;
pub mod gh;
pub mod git;
pub mod github_stacks;
pub mod gitlab_landing;
pub mod glab;
pub mod immutability;
pub mod journal;
mod land_maintenance;
pub mod managed_body;
pub mod operations;
pub mod output;
pub mod provider;
pub mod provider_error;
pub mod recovery;
mod remote_deletion;
pub mod review_creation;
pub mod stack;
pub mod stack_nav;
pub mod template;

/// Serialises unit tests that put fake `gh`/`glab` binaries on `PATH`.
#[cfg(test)]
pub(crate) static PATH_FAKE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
