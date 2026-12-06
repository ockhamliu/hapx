// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Formatting range discovery and a pure, deterministic document plan.
//!
//! This is the one owner of *which* files formatting may touch.
//! It deliberately does not format: no document content is read, no candidate
//! is built and nothing is written. The CLI and, through the shared
//! selection rules, the language server consume the plan.
//!
//! # Range contract
//!
//! 1. `--project-path DIR` names the project root; otherwise the project is
//!    discovered upward from the effective working directory (the directory
//!    after `-C/--directory`).
//! 2. `--modules` accepts comma-separated and repeated module names, validates
//!    them against `build-profile.json5` `modules[].name`, and takes each
//!    module's directory from its `srcPath`. Module targets (`module@target`)
//!    do not exist for formatting and are rejected. Selection never adds root
//!    configuration on top of an explicit module set.
//! 3. With no selection at the project root the plan contains every module and
//!    the root configuration (`AppScope`, `build-profile`, `oh-package`,
//!    `Hvigor`, `code-linter`). Inside a module it contains that module only.
//!    `--all` and an explicit `--project-path` without another range select the
//!    whole project.
//! 4. `PATH` selects an exact file or directory relative to the effective
//!    working directory and cannot be combined with `--modules` or `--all`.
//!    `--project-path` may be combined with any range.
//!
//! # Ignore and safety contract
//!
//! The plan respects every `.gitignore` from the project root to the selected
//! path, including nested files, and never traverses `.git`, `.idea`, `.hvigor`,
//! `node_modules`, `oh_modules`, `build` or `target`. Explicit paths bypass
//! neither rule. Directory symlinks are never followed, file symlinks are not
//! selected, canonical paths outside the project are rejected, and traversal is
//! bounded by [`PlanLimits`] and cooperative cancellation. The plan is
//! normalized, deduplicated, sorted by project-relative path and attached to
//! fixed default [`hapx_format::FormatOptions`]; creating it only reads.
//!
//! The sample-derived defaults and every formatter backend belong to other
//! issues (,,, ); this module only identifies the backend.

mod documents;
mod filesystem;
mod plan;
mod walk;

#[cfg(test)]
mod tests;

pub use documents::{DocumentKind, FormatBackend, default_format_options};
pub use plan::{
    FormatDocument, FormatPlan, FormatSelection, PlanLimits, discover, discover_with_limits,
};
