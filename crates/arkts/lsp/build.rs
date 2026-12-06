// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Build script: bake one compile-time build identity (`ARKTS_LSP_BUILD_ID`)
//! into the crate.
//!
//! The identity is resolved once, when the crate is compiled, through this
//! fallback chain. Every step is best-effort: the script never fails the build
//! and never requires a tool to be present.
//!
//! 1. **`HAPX_BUILD_ID`** — an explicit identity for the reproducible-build
//!    path, used as written (normalized to one token).
//! 2. **`git rev-parse --short HEAD`** in `CARGO_MANIFEST_DIR`, with `-dirty`
//!    appended for a modified or untracked file — the developer default.
//! 3. **`CARGO_PKG_VERSION-PROFILE-TARGET`** (for example
//!    `0.0.1-release-aarch64-apple-darwin`) — the release-tarball path that
//!    needs no `.git`, no `git` executable and no commit.
//!
//! When step 2 produced the id, the script also emits `cargo:rerun-if-changed`
//! for the Git files it consulted (`HEAD`, the loose ref `HEAD` names,
//! `packed-refs` and the index), so committing, checking out or staging
//! refreshes the identity on the next build without watching the whole `.git`
//! tree.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

/// The environment variable that pins the identity explicitly at build time.
const BUILD_ID_ENV: &str = "HAPX_BUILD_ID";
/// Placeholder for a Cargo variable a non-Cargo caller did not set.
const UNKNOWN: &str = "unknown";

fn main() {
    let identity = Identity::resolve();
    println!("cargo:rustc-env=ARKTS_LSP_BUILD_ID={}", identity.value);
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed={BUILD_ID_ENV}");
    for path in &identity.watch {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

/// The resolved identity plus the Git paths (if any) whose changes must trigger
/// a rebuild.
struct Identity {
    value: String,
    watch: Vec<PathBuf>,
}

impl Identity {
    /// Walk the fallback chain once.
    fn resolve() -> Self {
        if let Some(value) = explicit() {
            return Self {
                value,
                watch: Vec::new(),
            };
        }
        if let Some((value, watch)) = from_git() {
            return Self { value, watch };
        }
        Self {
            value: from_cargo(),
            watch: Vec::new(),
        }
    }
}

/// Step 1: the explicit `HAPX_BUILD_ID`, normalized to a single token. An
/// empty or all-whitespace value is treated as absent.
fn explicit() -> Option<String> {
    normalize(&env::var(BUILD_ID_ENV).ok()?)
}

/// Collapse a raw identity into one non-empty token: trim the ends and replace
/// internal whitespace or control characters with `-`.
fn normalize(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        trimmed
            .chars()
            .map(|ch| {
                if ch.is_whitespace() || ch.is_control() {
                    '-'
                } else {
                    ch
                }
            })
            .collect(),
    )
}

/// Step 2: the short commit plus `-dirty` when the worktree is not clean.
///
/// Returns `None` — and so falls through to step 3 — when Git is missing, the
/// manifest is not inside a repository, `HEAD` does not resolve (a fresh
/// repository with no commit), or the output is not a short hex object name.
fn from_git() -> Option<(String, Vec<PathBuf>)> {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR")?);
    let git_dir =
        PathBuf::from(git_output(&manifest, &["rev-parse", "--absolute-git-dir"])?.trim());
    if !git_dir.is_dir() {
        return None;
    }
    let sha = git_output(&manifest, &["rev-parse", "--short", "HEAD"])?;
    let sha = sha.trim();
    if sha.is_empty() || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    // `--porcelain` lists modified, staged and untracked (but not ignored)
    // paths: an untracked source file can change behavior, so it makes the
    // identity dirty too.
    let dirty = git_output(&manifest, &["status", "--porcelain"])
        .is_some_and(|status| !status.trim().is_empty());
    let mut value = sha.to_owned();
    if dirty {
        value.push_str("-dirty");
    }

    let mut watch = vec![
        git_dir.join("HEAD"),
        git_dir.join("packed-refs"),
        git_dir.join("index"),
    ];
    // A symbolic `HEAD` (`ref: refs/heads/<name>`) is updated by its ref file,
    // which a commit rewrites; a detached `HEAD` is updated directly.
    if let Ok(head) = fs::read_to_string(git_dir.join("HEAD"))
        && let Some(reference) = head.strip_prefix("ref: ")
    {
        watch.push(git_dir.join(reference.trim()));
    }
    Some((value, watch))
}

/// Run one Git command in `dir`, returning its stdout only on a zero exit.
/// Any failure (no `git` on `PATH`, a non-repository directory, a non-UTF-8
/// answer) is `None`, so the caller falls through instead of failing.
fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Step 3: the Cargo-provided facts, always available and tool-free.
fn from_cargo() -> String {
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| UNKNOWN.to_owned());
    let profile = env::var("PROFILE").unwrap_or_else(|_| UNKNOWN.to_owned());
    let target = env::var("TARGET").unwrap_or_else(|_| UNKNOWN.to_owned());
    format!("{version}-{profile}-{target}")
}
