//! The identity a persistent public-surface generation must match to be usable.
//!
//! A persisted index answers questions about declarations, signatures and
//! module surfaces. If any input that shaped those answers moved and the
//! generation is still loaded, every answer it gives is *stale but
//! well-formed* — the one failure mode the issue's risk section names
//! explicitly ("持久化 identity 若漏掉 ParseConfig/compiler options/SDK
//! identity 会返回陈旧且貌似完整的候选"). The identity below is therefore the
//! complete list of what a generation depends on, and a mismatch is a refusal,
//! never a partial reuse.
//!
//! It is also the generation's **directory name**: two snapshots that agree on
//! every component name the same generation, so a warm start finds the file a
//! previous session published and a disagreement can never be mistaken for one.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::path_key;

/// The on-disk schema of the index format itself (table layout, tags, string
/// encoding). A reader that does not know a version must refuse the file.
///
/// Version 2 appends one `postings` section to every module row: the
/// clause-level occurrence rows of third slice ([`PostingRow`]).
/// The public-surface rows and every rule that produces them are unchanged, so
/// this is a **layout** version only — [`INDEX_SEMANTICS_VERSION`] stays at 6.
/// An older generation has no postings section; the schema mismatch refuses it
/// and the loader performs the exact rebuild already defines, so the
/// lifecycle (atomic publication, failure cleanup, `SurfaceIndex::load`
/// validation) is untouched.
///
/// [`PostingRow`]: super::shard::PostingRow
pub const INDEX_SCHEMA_VERSION: u32 = 2;

/// The **semantics** version: what the index means.
///
/// Bumping it invalidates every persisted generation. It changes when the
/// publication rules do — a new export form, a changed type-only narrowing, a
/// different candidate ordering — because a generation written by the old rules
/// would answer names the new rules would not publish.
///
/// Version 2 adds the public **member** and **heritage** rows to a module row
/// and to the file's own-surface digest. Version 3 records each member's own
/// declaration kind. Version 4 takes the rows from the **projection's own
/// member surface** instead of re-walking an item — the entry point is
/// [`SdkSurface::declaration_at`](crate::analysis::sdk_surface::SdkSurface::declaration_at)
/// plus `members_of` ( corrected this note: it named
/// `resolve_name_in`, which resolves by name and was replaced by the
/// identity-based entry point), which adds the namespace `export { … }`
/// synthesis, an annotated declaration's value type, inherited members and
/// every other branch the live member builder has. Version 5 resolves a row
/// that names no declaration item the way the live path does before reading
/// that surface: the `export * as ns from '…'` row carries its **alias token**
/// as its declaration identity (so two aliases in one file are two owners, not
/// one), and its members come from the graph's export ladder
/// ([`ModuleGraph::resolve_export`](crate::analysis::ModuleGraph::resolve_export))
/// — the forwarded module's public surface. The manifest also records how many
/// rows could not be resolved at all (`IndexStats::unresolved_member_owners`),
/// so a forwarded module that is missing is a recorded gap rather than an
/// indistinguishable empty surface. An **ambient-only** declaration file is not
/// an indexed module (ambient areas and importable package areas are disjoint),
/// so a name only it declares publishes no rows — the documented limit the
/// architecture note carries, not a merge this version performs. A generation
/// written under an older version has no member rows or a narrower set, so it
/// must be discarded and rebuilt exactly.
///
/// Version 6 records, in each module row's `consumed` set, every **resolved
/// import target that is itself an indexed module**, not just the `export *`
/// chain. A module's member and heritage rows resolve inherited members and
/// annotated value types through its imports, so a base class in another file
/// changes a derived class's rows even when the derived file did not move. A
/// targeted rebuild invalidates on that edge, and a generation written under
/// version 5 does not carry it — reusing one would leave stale member rows. The
/// published rows and the on-disk schema are unchanged; only the dependency
/// record the invalidation reads gets the missing edges.
///
/// The occurrence posting rows added by third slice do **not** move
/// this constant: they do not publish a name, narrow a type or reorder a
/// candidate, so a generation written under version 6 still describes exactly
/// the same public surface. Their arrival is expressed by
/// [`INDEX_SCHEMA_VERSION`] 2 instead, which is the layout's own version.
pub const INDEX_SEMANTICS_VERSION: u32 = 6;

/// One component of an [`IndexIdentity`], as a stable digest.
///
/// The components are kept apart rather than folded into one number so a
/// diagnostic can say *which* identity moved — "the SDK changed" is actionable,
/// "the index is stale" is not.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexIdentity {
    /// [`INDEX_SCHEMA_VERSION`].
    pub schema: u32,
    /// [`INDEX_SEMANTICS_VERSION`].
    pub semantics: u32,
    /// The build identity of the code that wrote the generation.
    pub build: String,
    /// The SDK content identity: every package name the model indexes, plus the
    /// declaration-root spellings it owns.
    pub sdk: String,
    /// The project's parse/compiler configuration fingerprint: every published
    /// file's `ParseConfig` plus the source-root plan it was derived from.
    pub config: String,
    /// The project's **structure**: every path the snapshot knows with its
    /// language.
    ///
    /// Content is deliberately absent: a file's text moving must not move the
    /// identity, because that is exactly the change the incremental path reuses
    /// a generation across (the manifest's per-file digests decide it). Putting
    /// a content revision here would make every edit a cold rebuild and destroy
    /// the "body-only edit rebuilds nothing" property.
    pub project: String,
}

// Measurement state for the "one observation builds one identity" pin
// (`persistent.rs`'s counter tests); compiled only into test builds.
//
// It is thread-local for the same reason `encode_shard_calls` is: the test
// harness runs unit tests in parallel, and an observation builds its identity
// synchronously on the thread that drove it.
#[cfg(test)]
thread_local! {
    static IDENTITY_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many identities the current thread has computed.
#[cfg(test)]
pub(crate) fn identity_builds() -> usize {
    IDENTITY_BUILDS.with(std::cell::Cell::get)
}

impl IndexIdentity {
    /// The identity of the surface a snapshot would build.
    ///
    /// Every component is read from state the snapshot already holds; nothing
    /// here reads a provider, lowers a parse or consults the index itself.
    pub fn for_snapshot(snapshot: &AnalysisSnapshot) -> IndexIdentity {
        #[cfg(test)]
        IDENTITY_BUILDS.with(|calls| calls.set(calls.get() + 1));
        let mut packages = BTreeSet::new();
        let mut roots = BTreeSet::new();
        for name in snapshot.sdk.packages() {
            packages.insert(name.to_string());
            if let Some(target) = snapshot.sdk.resolve_target(name) {
                roots.insert(target.path().display().to_string());
            }
        }
        let sdk = digest_of(packages.iter().chain(roots.iter()));

        let mut config = Sha256::new();
        let mut project = Sha256::new();
        let mut paths: Vec<_> = snapshot
            .known_paths()
            .into_iter()
            .map(|p| path_key(&p))
            .collect();
        paths.sort();
        paths.dedup();
        for path in &paths {
            let language = snapshot
                .language_for_path(path)
                .map(|language| format!("{language:?}"))
                .unwrap_or_default();
            project.update(path.display().to_string().as_bytes());
            project.update([0]);
            project.update(language.as_bytes());
            project.update([0xff]);

            let parsed = snapshot.parse_config_for_path(path);
            config.update(path.display().to_string().as_bytes());
            config.update([0]);
            config.update(format!("{parsed:?}").as_bytes());
            config.update([0xff]);
        }

        IndexIdentity {
            schema: INDEX_SCHEMA_VERSION,
            semantics: INDEX_SEMANTICS_VERSION,
            build: build_identity(),
            sdk,
            config: hex(&config.finalize()),
            project: hex(&project.finalize()),
        }
    }

    /// The generation's directory name: a digest of every component.
    pub fn generation_name(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.schema.to_le_bytes());
        hasher.update(self.semantics.to_le_bytes());
        for component in [&self.build, &self.sdk, &self.config, &self.project] {
            hasher.update(component.as_bytes());
            hasher.update([0]);
        }
        format!("gen-{}", hex(&hasher.finalize()))
    }

    /// Whether two identities name the same generation.
    pub fn matches(&self, other: &IndexIdentity) -> bool {
        self == other
    }

    /// Which component moved, for a diagnostic. `None` when they agree.
    pub fn first_difference(&self, other: &IndexIdentity) -> Option<&'static str> {
        if self.schema != other.schema {
            return Some("schema");
        }
        if self.semantics != other.semantics {
            return Some("semantics");
        }
        if self.build != other.build {
            return Some("build");
        }
        if self.sdk != other.sdk {
            return Some("sdk");
        }
        if self.config != other.config {
            return Some("config");
        }
        if self.project != other.project {
            return Some("project");
        }
        None
    }
}

/// The build identity of this binary.
///
/// The crate version plus the package name: a build that changes the surface
/// rules must bump the version, and the value is deliberately **not** a
/// timestamp or a build hash, because two identical sources must produce the
/// same identity so a generation can be reused across processes.
pub fn build_identity() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

/// The SHA-256 digest of a sequence of strings, as hex.
pub fn digest_of<'a>(parts: impl IntoIterator<Item = &'a String>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex(&hasher.finalize())
}

/// The SHA-256 digest of one byte slice, as hex.
pub fn digest_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_digest_is_deterministic_and_component_sensitive() {
        let base = IndexIdentity {
            schema: 1,
            semantics: 1,
            build: "arkts-lsp 0.0.1".to_owned(),
            sdk: "a".to_owned(),
            config: "b".to_owned(),
            project: "c".to_owned(),
        };
        assert_eq!(base.generation_name(), base.clone().generation_name());
        assert!(base.matches(&base.clone()));
        assert_eq!(base.first_difference(&base.clone()), None);

        let mut moved = base.clone();
        moved.sdk = "d".to_owned();
        assert!(!base.matches(&moved));
        assert_ne!(base.generation_name(), moved.generation_name());
        assert_eq!(base.first_difference(&moved), Some("sdk"));
    }

    /// The two index versions are a deliberate pair, not a single number.
    ///
    /// `schema` is the on-disk layout (tables, tags, the `postings` section);
    /// `semantics` is what the rows mean (which exports, members and heritage
    /// edges are published). Changing either is an explicit edit of this
    /// assertion and the commit must say which of the two it is and why. A
    /// change that needs both is two changes, reviewed separately — bumping
    /// both "to be safe" makes the pair useless.
    #[test]
    fn the_index_version_pair_is_pinned_and_read_as_two_components() {
        assert_eq!(
            (INDEX_SCHEMA_VERSION, INDEX_SEMANTICS_VERSION),
            (2, 6),
            "index version pair: schema is the storage layout, semantics is what \
             the rows mean; edit this pin only with a layout-or-meaning reason, \
             and never bump both for the same reason"
        );

        // Pinning the numbers alone would still allow a reader to fold them
        // into one "version". These two identities differ only in one component
        // each, and both must be distinguishable from the base and from each
        // other.
        let base = IndexIdentity {
            schema: INDEX_SCHEMA_VERSION,
            semantics: INDEX_SEMANTICS_VERSION,
            build: "build".to_owned(),
            sdk: "sdk".to_owned(),
            config: "config".to_owned(),
            project: "project".to_owned(),
        };
        let schema_moved = IndexIdentity {
            schema: INDEX_SCHEMA_VERSION + 1,
            ..base.clone()
        };
        let semantics_moved = IndexIdentity {
            semantics: INDEX_SEMANTICS_VERSION + 1,
            ..base.clone()
        };
        assert_eq!(base.first_difference(&schema_moved), Some("schema"));
        assert_eq!(base.first_difference(&semantics_moved), Some("semantics"));
        assert!(!base.matches(&schema_moved));
        assert!(!base.matches(&semantics_moved));
        assert_ne!(base.generation_name(), schema_moved.generation_name());
        assert_ne!(base.generation_name(), semantics_moved.generation_name());
        assert_ne!(
            schema_moved.generation_name(),
            semantics_moved.generation_name(),
            "a schema move and a semantics move are different generations"
        );
    }

    #[test]
    fn the_identity_components_are_kept_apart() {
        // Moving two components in opposite directions must not cancel out:
        // each is hashed into its own field, and the directory name folds them
        // with a separator.
        let mut left = IndexIdentity {
            schema: 1,
            semantics: 1,
            build: "b".to_owned(),
            sdk: "x".to_owned(),
            config: "y".to_owned(),
            project: "z".to_owned(),
        };
        let mut right = left.clone();
        left.sdk = "xy".to_owned();
        left.config = String::new();
        right.sdk = "x".to_owned();
        right.config = "y".to_owned();
        assert_ne!(left.generation_name(), right.generation_name());
    }
}
