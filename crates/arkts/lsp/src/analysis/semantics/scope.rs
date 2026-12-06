//! Scope answers: the one way from a file to its module scope.
//!
//! The scope is the binder's output ([`bind_module`]) over the snapshot's parse:
//! the same rule as [`crate::analysis::scope::bind_parsed`], reached from the
//! facade so a consumer does not open the binder itself. The file's import
//! bindings come from the crate's one clause reader
//! ([`crate::analysis::item_tree::file_import_bindings`]), exactly as
//! `bind_parsed` reads them, so no consumer can bind a module scope while
//! forgetting the clause table.
//!
//! # Why the scope is taken from the host's binder bundle
//!
//! The host-owned semantic cache holds one binder bundle per parse, shared by a
//! module load, a check and every request over the same frozen inputs. Reading
//! that bundle is what makes the facade a **per-request** façade rather than a
//! second binder entry: the module graph's load and a scope question answer from
//! the same `Scope`. The bundle also builds the namespace, label and
//! brace-context indexes; navigation's loads read them, and the check pipeline's
//! one-time bundle build is the cost the pinned query counters now record
//! (`R-429-S1-SCOPE-BINDER-SHARING` closes here).
//!
//! The contract this module owns is the scope rule itself: one binder entry,
//! `bind_module` over the parse's own clause table, with no feature-layer call
//! to `bind_parsed`.

use std::sync::Arc;

use crate::analysis::labels::LabelIndex;
use crate::analysis::query::ParsedFile;
use crate::analysis::scope::Scope;
use crate::analysis::semantic_cache::BinderBundle;
use crate::base_db::FileId;
use crate::text::TextPosition;

use super::Semantics;

impl Semantics<'_, '_> {
    /// The file's module scope, in source order with nested scopes, or `None`
    /// when this snapshot cannot parse the file (no config, no published text,
    /// or a cancelled request).
    ///
    /// The scope is the **host-owned binder bundle's** module scope: the same
    /// tree a module load carries, built once per parse and shared by every
    /// request. Binding the parse again here would be the duplicate binder
    /// entry `R-429-S1-SCOPE-BINDER-SHARING` records.
    pub fn scope_of(&self, file: FileId) -> Option<Arc<Scope>> {
        let parsed = self.snapshot.parse_id(file)?;
        Some(self.scope_of_parsed(&parsed))
    }

    /// [`scope_of`](Self::scope_of) for a caller that already holds the
    /// snapshot's parse.
    ///
    /// The parse entry records a hit for the ask, so a caller that re-asked by
    /// [`FileId`] would add a cache ask it does not need. Crate-visible because
    /// the in-layer consumers (the check pipeline, the unresolved-name rule)
    /// already hold the parse.
    pub(crate) fn scope_of_parsed(&self, parsed: &Arc<ParsedFile>) -> Arc<Scope> {
        self.snapshot.binder_scope_of(parsed)
    }

    /// The one binder bundle a caller that needs both the scope and another
    /// bundled index must ask for.
    pub(crate) fn binder_bundle_of_parsed(&self, parsed: &Arc<ParsedFile>) -> Arc<BinderBundle> {
        self.snapshot.binder_bundle_of(parsed)
    }

    /// The binder-only scope for an analysis-internal caller that already owns
    /// the parse and does **not** need the module graph's indexes.
    ///
    /// The check pipeline and the unresolved-name rule run on files a request
    /// may never load; forcing the host bundle would lower the file and build
    /// the namespace/label/brace indexes for a scope-only read. They therefore
    /// keep the binder rule alone, exactly as before the facade existed. This is
    /// not a feature path: feature consumers ask [`scope_of`](Self::scope_of) or
    /// [`scope_of_parsed`](Self::scope_of_parsed), which read the one host
    /// bundle and are the contract `R-429-S1-SCOPE-BINDER-SHARING` pins.
    pub(crate) fn binding_scope_of_parsed(&self, parsed: &ParsedFile) -> Scope {
        crate::analysis::scope::bind_module(
            &parsed.output,
            &crate::analysis::item_tree::file_import_bindings(&parsed.output.green),
        )
    }

    /// The file's label index: every labelled statement with the `break`/
    /// `continue` targets that resolve to it.
    ///
    /// The index comes from the **same host-owned binder bundle** as
    /// [`label_at`](Self::label_at) — the one `references`, `highlight` and
    /// linked editing read — so the pairing rule (a jump resolves to the
    /// innermost enclosing label of that name) has one implementation and the
    /// three features cannot disagree about whether a jump belongs to a label.
    ///
    /// `None` when this snapshot cannot parse the file (no config, no published
    /// text, or a cancelled request).
    pub fn labels_of(&self, file: FileId) -> Option<Arc<LabelIndex>> {
        let parsed = self.snapshot.parse_id(file)?;
        let bundle = self.snapshot.binder_bundle_of(&parsed);
        Some(bundle.labels.clone())
    }

    /// The label declared at `at` in `file`, if any.
    ///
    /// A label is a declaration of its own space (`outer:` and its `break`/
    /// `continue` targets) rather than an outline/binder name slot; it is
    /// answered from the same host-owned binder bundle as the scope, so a
    /// navigation label question no longer re-reads a second label index.
    pub fn label_at(&self, file: FileId, at: TextPosition) -> Option<super::DefSite> {
        let parsed = self.snapshot.parse_id(file)?;
        let bundle = self.snapshot.binder_bundle_of(&parsed);
        let label = bundle.labels.label_at(at)?;
        Some(super::DefSite {
            file,
            name_range: label.name_range,
        })
    }

    /// The scope of a document the snapshot's parse entry cannot serve: a
    /// JSON/JSON5 configuration buffer, whose parser input has no source
    /// extension. This is the historical direct `parse` + `bind_parsed` path,
    /// moved behind the facade and deliberately **uncounted** — the snapshot's
    /// parse counters observe its own cache entry, not every parse in the crate
    /// (see `analysis::query`).
    ///
    /// Registered residual (`R-429-S1-DETACHED-OUTLINE`): the outline is the
    /// only consumer left that parses a document the snapshot does not own; it
    /// disappears when the outline reads the configuration model instead.
    pub fn detached_scope(text: &str) -> Arc<Scope> {
        Arc::new(crate::analysis::scope::bind_parsed(&crate::syntax::parse(
            text,
        )))
    }
}
