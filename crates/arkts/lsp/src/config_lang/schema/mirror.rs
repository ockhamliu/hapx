//! The read-only, hapx-managed representation of a Schema whose bytes live inside
//! an archive.
//!
//!  gives a config field key the exact range of its declaration inside
//! the trusted Schema. Two verified adapter entries live only inside a
//! version-stamped `*.jar`, where a `file:` URI would open bytes no editor can
//! read, so this module publishes such a member's bytes under the caller's own
//! cache root, **read-only** and named by their SHA-256, which is what makes a
//! definition range refer to a file the editor really can open.
//!
//! The lifecycle is explicit:
//!
//! * created only at load time, by the state owner, from bytes that already
//!   passed hash verification — never from a query (`R1-NO-QUERY-IO`);
//! * content-addressed (`hapx-schema-<role>-<sha256-16>.json`), so a reload with
//!   unchanged bytes reuses the file and a reload with changed bytes publishes a
//!   different name: no range from the previous Schema can be reached through the
//!   new registry;
//! * when a new digest is published the previous mirror of the **same role** is
//!   removed, and [`SchemaMirror::clear`] removes every file this type owns
//!   (matched by its own name prefix inside its own directory), so reload and
//!   shutdown leave no dangling copy;
//! * never inside the toolchain root: a vendor installation stays read-only, and
//! * a mirror that cannot be created or written degrades only that role's
//!   definition links to [`super::definition::SchemaPresentation::Unpublished`] —
//!   the Schema keeps validating, and no location outside the cache root is
//!   invented.
//!
//! # This is the only module in `config_lang` that writes a file
//!
//! [`super::definition`] answers a key position by walking the Schema source tree
//! the load already published, and that rule must keep a single honest property:
//! a query touches no disk. Splitting the write seam out of it is what lets the
//! lexical IO guard (`tests/project/loader_inputs.rs`) say so per **file** instead of
//! per **function**: this module is allowlisted because nothing a query runs can
//! reach it, while the query rule beside it stays free of that allowance. A file
//! that hosted both would have to claim an allowance covering its own query code.
//!
//! The two load-time Schema seams stay distinct: [`super::registry`]'s
//! `FsSchemaReader` is the single **read** point of the verified bytes, this type
//! is the single **write** point of their openable copy, and neither answers a
//! request.
//!
//! The direction is held by construction, not by comment: publishing happens in
//! [`super::registry`]'s load and in `server::dispatch`, both of which build the
//! state before any request exists, and the query path
//! ([`super::definition::definitions_at`], [`super::definition::declare`], and the
//! projection in [`crate::features::config`]) imports nothing from here.

use std::path::{Path, PathBuf};

use super::super::model::ConfigRole;

/// The prefix of every file [`SchemaMirror`] owns inside its directory.
const MIRROR_PREFIX: &str = "hapx-schema-";

/// The read-only, hapx-managed representation of a Schema whose bytes live inside
/// an archive.
///
/// Publishing is a **load-time** act, driven by the state owner with the cache
/// root it already owns ([`crate::config::ServerConfig::cache_root`]); a query
/// never writes. Everything this type creates is inside its own directory, named
/// with [`MIRROR_PREFIX`], marked read-only, and removed by the same type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMirror {
    dir: PathBuf,
}

impl SchemaMirror {
    /// A mirror publishing below `dir` (created on first publish).
    pub fn new(dir: PathBuf) -> SchemaMirror {
        SchemaMirror { dir }
    }

    /// The directory this mirror owns.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file name one role's bytes with one digest publish as.
    pub fn file_name(role: ConfigRole, digest_hex: &str) -> String {
        format!("{MIRROR_PREFIX}{}-{digest_hex}.json", role.name())
    }

    /// Publish `bytes` read-only and return the file to open.
    ///
    /// Idempotent on unchanged bytes (the content-addressed name means the same
    /// digest names the same file), and self-cleaning: a different digest for the
    /// same role replaces that role's previous mirror, so no stale copy stays
    /// reachable. An `Err` is the reason a caller reports as
    /// [`super::definition::SchemaPresentation::Unpublished`]; it never writes
    /// outside `dir`.
    pub fn publish(
        &self,
        role: ConfigRole,
        digest_hex: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(&self.dir).map_err(|error| {
            format!(
                "{}: cannot create the schema mirror directory: {error}",
                self.dir.display()
            )
        })?;
        let path = self.dir.join(Self::file_name(role, digest_hex));
        let existing = std::fs::read(&path).ok();
        if existing.as_deref() != Some(bytes) {
            if existing.is_some() {
                // The file is read-only by construction, so it has to be removed
                // before it can be rewritten; a removal failure is the reason.
                std::fs::remove_file(&path).map_err(|error| {
                    format!(
                        "{}: stale mirror could not be replaced: {error}",
                        path.display()
                    )
                })?;
            }
            std::fs::write(&path, bytes).map_err(|error| {
                format!(
                    "{}: read-only mirror could not be written: {error}",
                    path.display()
                )
            })?;
            let mut permissions = std::fs::metadata(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?
                .permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&path, permissions).map_err(|error| {
                format!(
                    "{}: mirror could not be made read-only: {error}",
                    path.display()
                )
            })?;
            self.remove_stale(role, digest_hex);
        }
        Ok(path)
    }

    /// Remove every other mirror of `role`, keeping only the one just published.
    ///
    /// A removal failure is not a load failure: a leftover copy below the cache
    /// root is inert (no registry points at it), and the next publish or
    /// [`SchemaMirror::clear`] takes it. That is why the answer is silent here and
    /// counted in [`SchemaMirror::clear`], which is the caller-facing cleanup.
    fn remove_stale(&self, role: ConfigRole, keep_digest: &str) {
        let prefix = format!("{MIRROR_PREFIX}{}-", role.name());
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(digest) = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".json"))
            else {
                continue;
            };
            if digest == keep_digest || !is_digest(digest) {
                continue;
            }
            let _ = std::fs::remove_file(entry.path());
        }
    }

    /// Remove every file this mirror owns below its directory, and report how many
    /// went. Used by a shutdown or a toolchain change; it matches only
    /// [`MIRROR_PREFIX`]-named files inside [`SchemaMirror::dir`], so nothing that
    /// hapx did not publish is ever touched.
    pub fn clear(&self) -> Result<usize, String> {
        let entries = std::fs::read_dir(&self.dir)
            .map_err(|error| format!("{}: {error}", self.dir.display()))?;
        let mut removed = 0;
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(rest) = name.strip_prefix(MIRROR_PREFIX) else {
                continue;
            };
            let Some(digest) = rest
                .rsplit('-')
                .next()
                .and_then(|tail| tail.strip_suffix(".json"))
            else {
                continue;
            };
            if !is_digest(digest) {
                continue;
            }
            let path = entry.path();
            // A mirror file is read-only by construction, but removing it needs
            // write permission on the directory, not on the file; that holds on
            // Unix. Where it does not, the copy is left in place and simply is
            // not counted: a leftover below the cache root is inert, and `clear`
            // never claims a deletion it did not perform.
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Whether `text` is the lowercase hex digest suffix a mirror name carries.
fn is_digest(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}
