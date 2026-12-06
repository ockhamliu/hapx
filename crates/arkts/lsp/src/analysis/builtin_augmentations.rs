//! **Built-in interface augmentations** a project's global declarations merge
//! into the pinned wrapper types.
//!
//! # Why the fact exists
//!
//! [`crate::analysis::member_lookup`] proves a primitive/literal/`object`
//! member absent against the **pinned** `lib.esnext.d.ts` surface. That proof
//! is only sound while the program cannot add a member: TypeScript declaration
//! merging lets a project write
//!
//! ```text
//! interface String { foo(): string; }   // a script's top level, or
//! declare global { interface String { … } }
//! ```
//!
//! and then `s.foo` is a legal member of `string`. Reporting TS 2339 there is
//! the wrong-direction false positive this fact prevents.
//!
//! # What it records, and what it does not
//!
//! It records **names**, not a wrapper-wide verdict: for each built-in
//! interface ([`BuiltinSurface`]) the member names the program adds. A name the
//! augmentation does not add stays absent, so `interface String { foo }` still
//! leaves `s.zzz` and `s.isWellFormed` as TS 2339, and `interface Number { bar }`
//! leaves `n.length` reportable. Three widenings are explicit:
//!
//! * an **index signature** (`interface String { [k: string]: number }`) adds
//!   an unbounded name set, so that surface is *open* and every name is
//!   suppressed;
//! * an **`extends` clause** (or type parameters) is heritage this fact does
//!   not resolve, so the surface is open for the same reason;
//! * an **incomplete** fact (a project input that could not be parsed, a load
//!   that was truncated, the [`MAX_AUGMENTATION_FILES`] bound) suppresses every
//!   name: an unread declaration could have added it.
//!
//! `interface Object` adds its names to **every** surface, because every value
//! inherits `Object.prototype`.
//!
//! # Sources
//!
//! Only two declaration shapes are globals, and the committed DevEco LSP
//! (`standardIndex.js`, SHA-256 `9b189bd4…e535`) is authoritative for the
//! project/ETS module semantics that decides them:
//!
//! * a **declaration file**'s top-level `interface X` — `.d.ets`/`.d.ts`, when
//!   the file is script-shaped (no top-level `import`/`export`, the same shape
//!   [`crate::analysis::unresolved_names`] already uses); and
//! * the members of a top-level `declare global { … }` block, in a script or a
//!   module, source or declaration file.
//!
//! A **source** `.ets`/`.ts` file's top-level `interface X` is **local**: the
//! committed reference reports TS 2339 for `s.foo` even when the same file (or
//! another source file) writes `interface String { foo }`, so absorbing it
//! would be a false negative. A module's own top-level `interface X` and a
//! `namespace` member are local for the same reason; neither is recorded.
//!
//! (The single-file TypeScript `type_oracle` accepts a source script's
//! `interface String` instead. That harness compiles the file as a global
//! program, not as a DevEco ETS project file, so it is a **口径 difference**,
//! not a pass: the standardIndex oracle above is the reference for this rule.)
//!
//! The fact is built from **already parsed item trees** — the checked file's
//! own parse for the pure entry, and the snapshot's published inputs for the
//! project-wide fact — never from a second parser or a text scan of member
//! bodies. A cheap `interface` keyword presence check on the already-loaded
//! text skips files that cannot declare one.
//!
//! # Cost
//!
//! [`crate::analysis::AnalysisSnapshot::builtin_augmentations`] builds the
//! project fact **once per snapshot** (a `OnceLock`) and shares it with every
//! file that snapshot checks, so a batch check of `F` files reads the fact
//! once, not `F` times. Only inputs whose text contains the `interface` keyword
//! are parsed, and the parses come from the snapshot's shared parse entry, so
//! consecutive snapshots reuse them. [`MAX_AUGMENTATION_FILES`] bounds the
//! candidates; past it the fact is incomplete and fails closed.

use std::collections::BTreeSet;
use std::path::Path;

use crate::analysis::member_lookup::BuiltinSurface;
use crate::analysis::syntax_role::is_module_shape;
use crate::syntax::ast::{Item, ItemKind, Module};
use crate::text::TextRange;

/// Hard bound on the project files whose declarations one augmentation fact
/// reads.
///
/// Chosen above every measured project here and equal to the checker's default
/// file-read budget, so a normal project is fully observed. Past it the fact is
/// incomplete and every augmented name fails closed — never a partially read
/// surface presented as complete.
pub const MAX_AUGMENTATION_FILES: usize = 4096;

const SURFACES: usize = 6;

/// A source of the project-wide augmentation fact, asked **only** when a
/// primitive/`object` member absence is about to be published (
///
/// The trait keeps the type stage free of the snapshot: `analysis::check`
/// implements it over the snapshot's one `OnceLock`-built fact, so a file with
/// no such candidate never pays for the build, and a batch check builds it at
/// most once. [`BuiltinAugmentations`] itself stays the whole answer.
pub trait BuiltinAugmentationSource {
    /// The project-wide fact (built on first ask by the implementation).
    fn augmentations(&self) -> &BuiltinAugmentations;
}

/// A one-file source: the pure type entry has no project beyond the parsed
/// file, so its fact is the file's own global declarations.
pub(crate) struct LocalAugmentations(pub(crate) BuiltinAugmentations);

impl BuiltinAugmentationSource for LocalAugmentations {
    fn augmentations(&self) -> &BuiltinAugmentations {
        &self.0
    }
}

/// The member names the checked program's **global declarations** merge into
/// the built-in interfaces, per surface, plus how completely that was observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinAugmentations {
    added: [BTreeSet<Box<str>>; SURFACES],
    open: [bool; SURFACES],
    complete: bool,
}

impl Default for BuiltinAugmentations {
    fn default() -> BuiltinAugmentations {
        BuiltinAugmentations::complete()
    }
}

impl BuiltinAugmentations {
    /// A complete fact that augments nothing: what a program with no global
    /// interface declarations has.
    pub(crate) fn complete() -> BuiltinAugmentations {
        BuiltinAugmentations {
            added: std::array::from_fn(|_| BTreeSet::new()),
            open: [false; SURFACES],
            complete: true,
        }
    }

    /// The checked file's own global declarations.
    ///
    /// The pure type entry ([`crate::analysis::ty::diagnostics::type_diagnostics`])
    /// has no project beyond the parsed file, so this is its whole fact; the
    /// production entry passes the snapshot's project-wide fact instead. A
    /// pure-entry file has no path, so it is treated as a **source** file:
    /// script-level interfaces only count for declaration files, which the
    /// snapshot fact knows by suffix.
    pub(crate) fn of_module(
        module: &Module,
        text: &str,
        declaration_file: bool,
    ) -> BuiltinAugmentations {
        let mut fact = BuiltinAugmentations::complete();
        fact.absorb_module(module, text, declaration_file);
        fact
    }

    /// Mark the fact as unable to prove any name un-augmented.
    pub(crate) fn mark_incomplete(&mut self) {
        self.complete = false;
    }

    /// Whether the fact was observed completely.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Whether the program may add `name` to `surface`'s built-in interface, so
    /// the member-existence rule must not report it missing.
    ///
    /// An incomplete fact answers `true` for every name: an unread declaration
    /// could have added it, and silence is the only honest answer.
    pub fn may_declare(&self, surface: BuiltinSurface, name: &str) -> bool {
        if !self.complete {
            return true;
        }
        let slot = surface.index();
        let object = BuiltinSurface::Object.index();
        self.open[slot]
            || self.open[object]
            || self.added[slot].contains(name)
            || self.added[object].contains(name)
    }

    /// Whether a published input can move the project-wide fact, and whether
    /// the fact's builder must therefore read it.
    ///
    /// `text` is the input's published text, `None` when the snapshot cannot
    /// read it. Both ways an input moves the fact are covered:
    ///
    /// * it is a **candidate** — a `.ets`/`.ts` text spelling `interface`, and
    ///   for a source file also `declare` (a source script's top-level
    ///   interface is local; only its `declare global` block augments). A
    ///   candidate is parsed, so a parse error inside it makes the fact
    ///   incomplete;
    /// * it **cannot be read at all** — an unreadable input makes the fact
    ///   incomplete whatever it could have declared.
    ///
    /// This is the fact's own cheap prefilter, published because a caller that
    /// wants to prove the fact unchanged over a changed input has to ask the
    /// same question: a text this answers `false` for cannot move the fact,
    /// whatever else in it changed.
    pub(crate) fn moves_project_fact(path: &Path, text: Option<&str>) -> bool {
        if !is_fact_input(path) {
            return false;
        }
        let Some(text) = text else {
            return true;
        };
        if !text.contains("interface") {
            return false;
        }
        is_declaration_file(path) || text.contains("declare")
    }
    /// Record every global built-in interface declaration `module` carries.
    ///
    /// `text` is the module's own source: the one read of a declaration's
    /// header and member spans that tells an index signature (`[k: string]`,
    /// which parses as a named field) and an `extends` header apart from an
    /// ordinary member.
    pub(crate) fn absorb_module(&mut self, module: &Module, text: &str, declaration_file: bool) {
        // A script's top-level interfaces are globals only in a **declaration**
        // file; a source `.ets`/`.ts` script's are local (standardIndex
        // reports TS 2339 for them). `declare global` members count either way.
        let script = declaration_file && !is_module_shape(module);
        for (index, item) in module.items.iter().enumerate() {
            if script && item.kind == ItemKind::Interface {
                self.absorb_interface(item, text);
                continue;
            }
            if item.kind == ItemKind::Block
                && index > 0
                && is_declare_global_header(&module.items[index - 1], text)
            {
                for member in &item.members {
                    if member.kind == ItemKind::Interface {
                        self.absorb_interface(member, text);
                    }
                }
            }
        }
    }

    /// Record one augmentation interface's member names.
    fn absorb_interface(&mut self, item: &Item, text: &str) {
        let Some(name) = item.name.as_deref() else {
            return;
        };
        let Some(surface) = builtin_surface_for_name(name) else {
            return;
        };
        let slot = surface.index();
        // The declaration's heritage and type parameters are beyond this fact,
        // so a header that writes one opens the surface for every name.
        let header_end = item
            .body_range
            .map_or(item.range.end(), |body| body.start());
        let header = text_range_slice(text, TextRange::new(item.range.start(), header_end))
            .unwrap_or_default();
        if header.contains("extends") || header.contains('<') {
            self.open[slot] = true;
        }
        for member in &item.members {
            let Some(slice) = text_range_slice(text, member.range) else {
                self.open[slot] = true;
                continue;
            };
            if slice.trim_start().starts_with('[') {
                // An index signature adds an unbounded name set.
                self.open[slot] = true;
                continue;
            }
            match member.name.as_deref() {
                Some(name) => {
                    self.added[slot].insert(name.into());
                }
                // A member with no name (a call/construct signature) is not a
                // property this fact can enumerate; fail closed for the surface
                // rather than guess.
                None => self.open[slot] = true,
            }
        }
    }
}

/// The built-in interface a **declaration name** augments, or `None` for every
/// other name.
fn builtin_surface_for_name(name: &str) -> Option<BuiltinSurface> {
    match name {
        "String" => Some(BuiltinSurface::String),
        "Number" => Some(BuiltinSurface::Number),
        "Boolean" => Some(BuiltinSurface::Boolean),
        "BigInt" => Some(BuiltinSurface::BigInt),
        "Symbol" => Some(BuiltinSurface::Symbol),
        "Object" => Some(BuiltinSurface::Object),
        _ => None,
    }
}

/// Whether `item` is the `declare global` statement that introduces the block
/// after it.
///
/// The parser lowers `declare global { … }` to a statement item followed by a
/// block item, so the header is the sibling's own text. Only a top-level pair
/// is consulted: a `namespace` member is not a global.
fn is_declare_global_header(item: &Item, text: &str) -> bool {
    if item.kind != ItemKind::Statement {
        return false;
    }
    let Some(slice) = text_range_slice(text, item.range) else {
        return false;
    };
    let slice = slice.trim();
    slice.starts_with("declare") && slice.ends_with("global")
}

/// Whether `path` is a published input the project-wide fact reads at all: an
/// `.ets`/`.ts` file. A manifest, a resource or a configuration input carries
/// no interface declaration.
///
/// A name that is not even UTF-8 answers `true`: the fact cannot classify it,
/// and the builder fails closed on it rather than proving it harmless.
pub(crate) fn is_fact_input(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_none_or(|name| name.ends_with(".ets") || name.ends_with(".ts"))
}

/// Whether `path` is a declaration bundle (`.d.ets`/`.d.ts`), the one shape
/// whose **top-level** interfaces are global.
fn is_declaration_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".d.ets") || name.ends_with(".d.ts"))
}

/// `text[range]`, or `None` when the range is not a valid slice of `text`.
fn text_range_slice(text: &str, range: TextRange) -> Option<&str> {
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    (start <= end).then(|| text.get(start..end)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn module_of(source: &str) -> Module {
        parse_with_config(source, ParseConfig::arkts()).module
    }

    fn fact(source: &str) -> BuiltinAugmentations {
        BuiltinAugmentations::of_module(&module_of(source), source, true)
    }

    fn source_fact(source: &str) -> BuiltinAugmentations {
        BuiltinAugmentations::of_module(&module_of(source), source, false)
    }

    #[test]
    fn a_declaration_file_interface_adds_exactly_its_member_names() {
        let fact = fact("interface String { foo(): string; bar?: number; }");
        assert!(fact.may_declare(BuiltinSurface::String, "foo"));
        assert!(fact.may_declare(BuiltinSurface::String, "bar"));
        assert!(
            !fact.may_declare(BuiltinSurface::String, "zzz"),
            "only the names the augmentation adds are suppressed"
        );
        assert!(!fact.may_declare(BuiltinSurface::String, "isWellFormed"));
        assert!(!fact.may_declare(BuiltinSurface::Number, "length"));
        assert!(fact.is_complete());
    }

    #[test]
    fn a_source_script_interface_is_local() {
        // The committed standardIndex oracle reports 2339 for `s.foo` when the
        // writer is a source `.ets`/`.ts` script; only declaration files
        // contribute script-level globals.
        for source in [
            "interface String { foo(): string; }",
            "export const marker = 1;\ninterface String { foo(): string; }",
        ] {
            let fact = source_fact(source);
            assert!(
                !fact.may_declare(BuiltinSurface::String, "foo"),
                "a source script's interface is local: {source:?}"
            );
            assert!(!fact.may_declare(BuiltinSurface::String, "zzz"));
        }
    }

    #[test]
    fn a_declare_global_block_member_is_global_in_a_source_file() {
        // `declare global` is explicit and counts in source files too (it is
        // the module-augmentation spelling), even though a source top-level
        // interface does not.
        let fact = source_fact(
            "export const marker = 1;\ndeclare global { interface String { foo(): string; } }",
        );
        assert!(fact.may_declare(BuiltinSurface::String, "foo"));
        assert!(!fact.may_declare(BuiltinSurface::String, "zzz"));
    }

    #[test]
    fn every_builtin_interface_is_recorded() {
        for (name, surface) in [
            ("String", BuiltinSurface::String),
            ("Number", BuiltinSurface::Number),
            ("Boolean", BuiltinSurface::Boolean),
            ("BigInt", BuiltinSurface::BigInt),
            ("Symbol", BuiltinSurface::Symbol),
            ("Object", BuiltinSurface::Object),
        ] {
            let fact = fact(&format!("interface {name} {{ extra: number; }}"));
            assert!(fact.may_declare(surface, "extra"), "{name}");
        }
    }

    #[test]
    fn an_object_augmentation_extends_every_surface() {
        let fact = fact("interface Object { extra: number; }");
        for surface in [
            BuiltinSurface::String,
            BuiltinSurface::Number,
            BuiltinSurface::Boolean,
            BuiltinSurface::BigInt,
            BuiltinSurface::Symbol,
            BuiltinSurface::Object,
        ] {
            assert!(fact.may_declare(surface, "extra"), "{surface:?}");
            assert!(!fact.may_declare(surface, "length"), "{surface:?}");
        }
    }

    #[test]
    fn a_module_scoped_interface_is_not_global() {
        for source in [
            "export const marker = 1;\ninterface String { foo(): string; }",
            "import './side';\ninterface Number { foo(): number; }",
            "interface String { foo(): string; }\nexport const marker = 1;",
        ] {
            let fact = fact(source);
            assert!(
                !fact.may_declare(BuiltinSurface::String, "foo")
                    && !fact.may_declare(BuiltinSurface::Number, "foo"),
                "a module-local interface is local: {source:?}"
            );
        }
    }

    #[test]
    fn a_namespace_member_is_not_global() {
        let fact = fact("namespace N { interface String { foo(): string; } }");
        assert!(
            !fact.may_declare(BuiltinSurface::String, "foo"),
            "a namespace member does not merge into the global interface"
        );
    }

    #[test]
    fn a_declare_global_block_member_is_global() {
        let fact = fact(
            "export const marker = 1;\ndeclare global { interface String { foo(): string; } }",
        );
        assert!(fact.may_declare(BuiltinSurface::String, "foo"));
        assert!(!fact.may_declare(BuiltinSurface::String, "zzz"));
    }

    #[test]
    fn an_index_signature_opens_the_surface() {
        let fact = fact("interface String { [k: string]: number; }");
        assert!(fact.may_declare(BuiltinSurface::String, "zzz"));
        assert!(
            !fact.may_declare(BuiltinSurface::Number, "length"),
            "the opening is per surface"
        );
    }

    #[test]
    fn heritage_opens_the_surface() {
        let source =
            "interface Base { bar: number; }\ninterface String extends Base { foo(): string; }";
        // The base is a separate interface declaration in the same script; the
        // String augmentation itself writes `extends`, so the fact opens.
        let fact = fact(source);
        assert!(fact.may_declare(BuiltinSurface::String, "bar"));
        assert!(fact.may_declare(BuiltinSurface::String, "anything"));
    }

    #[test]
    fn a_non_interface_spelling_augments_nothing() {
        for source in [
            "type String = { foo: string };",
            "class String { foo = 1; }",
            "enum Number { A }",
        ] {
            let fact = fact(source);
            for surface in [
                BuiltinSurface::String,
                BuiltinSurface::Number,
                BuiltinSurface::Object,
            ] {
                assert!(!fact.may_declare(surface, "foo"), "{source:?}");
            }
        }
    }

    /// The one predicate the builder and the watch's reuse guard share: which
    /// inputs can move the fact. A source file needs both keywords (`interface`
    /// is local there unless `declare global` introduces it), a declaration
    /// file needs only `interface`, an unreadable candidate always counts, and
    /// a non-source input never does.
    #[test]
    fn only_a_candidate_text_or_an_unreadable_input_moves_the_fact() {
        let source = Path::new("/p/entry/src/main/ets/pages/Index.ets");
        let declaration = Path::new("/p/entry/src/main/ets/pages/Index.d.ets");
        let manifest = Path::new("/p/entry/src/main/module.json5");

        assert!(!BuiltinAugmentations::moves_project_fact(
            source,
            Some("export const a = 1;\n")
        ));
        assert!(
            !BuiltinAugmentations::moves_project_fact(
                source,
                Some("interface Foo { a: number; }\nexport const a = 1;\n"),
            ),
            "a source's top-level interface is local: it cannot move the fact"
        );
        assert!(BuiltinAugmentations::moves_project_fact(
            source,
            Some("declare global { interface String { tag(): string; } }\n"),
        ));
        assert!(BuiltinAugmentations::moves_project_fact(
            declaration,
            Some("interface String { tag(): string; }\n"),
        ));
        assert!(
            BuiltinAugmentations::moves_project_fact(source, None),
            "an input the snapshot cannot read makes the fact incomplete"
        );
        assert!(!BuiltinAugmentations::moves_project_fact(manifest, None));
        assert!(!BuiltinAugmentations::moves_project_fact(
            manifest,
            Some("{}")
        ));
    }

    #[test]
    fn an_incomplete_fact_suppresses_every_name() {
        let mut fact = BuiltinAugmentations::complete();
        fact.mark_incomplete();
        for surface in [
            BuiltinSurface::String,
            BuiltinSurface::Number,
            BuiltinSurface::Object,
        ] {
            assert!(fact.may_declare(surface, "zzz"));
        }
        assert!(!fact.is_complete());
        assert!(BuiltinAugmentations::complete().is_complete());
    }
}
