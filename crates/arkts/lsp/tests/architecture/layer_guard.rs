//! Structural guards for the single-source invariants the crate rests on
//! (`R2-CARET-SINGLE-ENTRY`, `R2-REQUEST-CONTEXT`, `R2-FEATURES-LSP-PROJECTION`,
//! `R2-FEATURE-NAV-SPLIT`, `R0-AMBIENT-LAYOUT-SINGLE-SOURCE`).
//!
//! Six invariants, each pinned so that breaking it is an explicit edit
//! rather than an accident:
//!
//! 1. **One caret entry.** Inside `src/features/**`, only `caret.rs` lexes a
//!    document and only `caret.rs` turns an LSP position into an internal byte
//!    offset. Every other conversion site must be an entry of
//!    [`CARET_EXEMPT`] carrying the task that owns it.
//! 2. **Protocol types stay at the adapter edge.** No module of
//!    `src/{analysis,syntax,resolution,base_db,project}/**` names `lsp_types`;
//!    the single exemption is [`PROTOCOL_EXEMPT`].
//! 3. **One module graph per request.** The `ModuleGraph::new` call sites of
//!    `src/features/**` are the literal ledger [`FEATURE_GRAPH_SITES`], so a
//!    new construction site fails this test until the ledger is edited.
//! 4. **The navigation family is a module family.** Its module count and each
//!    module's line ceiling are [`NAVIGATION_MODULES`] and
//!    [`NAVIGATION_FILE_CEILING`], so `src/features/navigation/**` cannot
//!    silently collapse back into the one 8,320-line file `R2-FEATURE-NAV-SPLIT`
//!    split it out of. The family also carries no **protocol coordinate** in its
//!    model or its answers: `lsp_types::Location` and `lsp_types::Range` appear
//!    in no module of it, and `lsp_types::Position` only in [`NAVIGATION_POSITION`]
//!    — the caret entry's input, the token memo's conversion, and the two
//!    position-based refusal probes (, ) — each recorded with the reason
//!    it receives one.
//! 5. **The semantic axes are enumerable.** Each axis of the navigation family is
//!    an ordered clause registry its entry walks; the three registries'
//!    lengths are [`AXIS_REGISTRIES`], so adding a shape is an explicit edit of
//!    this literal as well as of the registry.
//! 6. **The SDK's ambient surface has one owner per axis.** The layout — which
//!    directories are ambient, which suffixes count, whether a path is an
//!    ambient declaration — lives only in `resolution/sdk.rs`, and the
//!    declaration-name extraction only in `resolution/ambient.rs`. Every other
//!    module derives from `SdkModel`'s accessors (`ambient_index`,
//!    `ambient_files`, `is_ambient_declaration`, `area_of`), so a second
//!    layout spelling or a second name scanner is an explicit edit of the
//!    owner list this guard pins.
//! 7. **The capability layer is pure.** No module of `src/features/**` names the
//!    session's machinery (`Connection`, `TaskPool`, `Cancellation`,
//!    `ServerState`, `crate::server`), so the routing/policy owner that
//!    `server::dispatch` calls cannot become a session component
//!    again. A doc link is not a dependency — the scan reads code only. (IO is
//!    already pinned by `tests/database/no_query_io.rs`; this invariant adds
//!    only the session-dependency half.)
//! 8. **The semantic facade lives in `analysis` and is declared once.** The
//!    `Semantics` type is declared only in `src/analysis/semantics/mod.rs`
//!    the feature layer consumes it and may not grow a second facade,
//!    which is the dependency direction the layer guard already imposes.
//!
//! The scan reads *code*: comments and `#[cfg(test)]` items are blanked first,
//! so prose (the modules' "no `lsp_types`" notes included) and test fixtures
//! cannot make it pass or fail. It is lexical, and this is what it can honestly
//! claim — no production line of those directories spells one of the shapes.
//! It cannot see a conversion that spells no method call (a macro, a helper in
//! another module) nor a protocol type reached through a re-export.
//!
//! Every exemption is checked in both directions: a listed file that no longer
//! matches anything fails the test too, so a stale exemption cannot outlive the
//! site it was recorded for.

use std::path::{Path, PathBuf};

/// The module the caret invariant is *about*: the single entry that lexes and
/// converts positions. It is not an exemption — it is the subject.
const CARET_ENTRY: &str = "caret.rs";

/// The other files of `src/features/**` that may lex or convert positions, with
/// the task that owns each exemption.
///
/// * `navigation/tokens.rs` — the navigation family's **one** coordinate
///   boundary, the module that owns the per-request token memo. Every other
///   module of the family reads its token run through that memo (the ten `lex(`
///   bypasses `R2-FEATURE-NAV-SPLIT` measured are gone), and the caret's
///   position → offset conversion and the internal → display rendering live
///   beside it for the same reason. One entry, not the whole family: adding a
///   lex or a conversion anywhere else in `navigation/**` fails this test.
/// * `lsp_projection.rs` — the opposite direction (byte offset → LSP range) at
///   the adapter edge, in `features/`. The position → offset direction stays
///   `caret.rs`'s.
const CARET_EXEMPT: &[(&str, &str)] = &[
    ("navigation/tokens.rs", "R2-FEATURE-NAV-SPLIT"),
    ("lsp_projection.rs", "R2-FEATURES-LSP-PROJECTION"),
];

/// The lower layers' files that may name `lsp_types`, relative to `src/`.
const PROTOCOL_EXEMPT: &[(&str, &str)] = &[(
    "analysis/host.rs",
    "R2-ANALYSIS-HOST-LSP-INPUT: the host's change-event input is an LSP parameter",
)];

/// The `ModuleGraph::new` call sites of `src/features/**`, per file. One is
/// enough: a request holds one request context, whose navigation core owns the
/// graph. Growth is an explicit edit of this ledger.
const FEATURE_GRAPH_SITES: &[(&str, usize)] = &[("navigation/mod.rs", 1)];

/// The direct `snapshot.semantics()` sites of `src/features/**`, per file.
///
/// `RequestContext::semantics()` is the request session and the only facade
/// entry a feature should use. `snapshot.semantics()` constructs an owned
/// facade (`Semantics::new`) with its own graph; the last S1 consumer
/// (`document_symbol.rs`) moved to the request session, so no feature module
/// constructs a facade directly. Pinned so a new direct site is an explicit
/// edit, not an invisible second facade.
const FEATURE_DIRECT_SEMANTICS_SITES: &[(&str, usize, &str)] = &[];

/// The one semantic facade declaration: `src/analysis/semantics/mod.rs`.
///
/// The facade type is `Semantics`; the scan below looks for `pub struct Semantics`
/// over the whole `src/` tree so a feature-layer copy — which would invert the
/// dependency direction or duplicate the query surface — reddens immediately.
const SEMANTICS_DECLARATION: &str = "analysis/semantics/mod.rs";

/// The directories that must stay `lsp_types`-free.
const LOWER_LAYERS: &[&str] = &[
    "analysis",
    "syntax",
    "resolution",
    "base_db",
    "project",
    "config_lang",
    "resources",
];

/// The navigation family's module count and per-file line ceiling
/// (`R2-FEATURE-NAV-SPLIT`, task N1). One file of 8,320 lines became this many
/// modules, and no module may grow past the ceiling: a change that would push
/// one over has to add a module instead, which is the whole point of the split.
///
/// The ceiling is the family's charter limit. The largest module currently
/// stays below it, and growth past it requires another module rather than a
/// higher limit.
///
/// The module count moves one module at a time: a file that would pass the
/// ceiling is split rather than the limit raised. The guard's observed count is
/// the authority when this file is edited.
const NAVIGATION_MODULES: usize = 48;
const NAVIGATION_FILE_CEILING: usize = 1_100;

/// The navigation family's `lsp_types::Position` **sites**, per file, with the
/// count and the reason each one **receives** a protocol position (task N3).
///
/// The family answers in the crate's own coordinates: no module of
/// `src/features/navigation/**` builds or stores an `lsp_types::Location` or
/// `lsp_types::Range` — that projection is `lsp_projection.rs`'s, and the pin
/// below rejects the **bare** `Range`/`Location` token as well as the
/// `lsp_types::`-qualified spelling, because a group import
/// (`use lsp_types::{Position, Range};`) would otherwise walk straight through a
/// qualified-spelling-only scan. What remains is the
/// protocol *input*: the request's caret position, which
/// `resolver::identifier_at` (outside this family's boundary) also reads, so the
/// caret entry has to take one rather than an offset.
///
/// The count is per file, like `FEATURE_GRAPH_SITES`: a second position site in
/// a ledgered file is an edit of this literal, not a free addition.
const NAVIGATION_POSITION: &[(&str, usize, &str)] = &[
    (
        "anchor.rs",
        1,
        "the caret entry's input, which must read the position before it resolves",
    ),
    (
        "anchor/path.rs",
        1,
        "the package-header gate's position input, read before the feature \
         fallbacks can reinterpret the header as a same-named member",
    ),
    (
        "qualified.rs",
        1,
        "the qualified-chain refusal's own probe (), which must read the position \
         before the caret resolves",
    ),
    (
        "re_export.rs",
        2,
        "the named re-export clause refusal's own probe () and the module \
         target of `export * as ns` (a namespace, not a declaration token), \
         both of which must read the position before the caret resolves",
    ),
    (
        "dynamic_import.rs",
        2,
        "the dynamic-import rename refusal's own probe () at its \
         position-taking entry and at the refusal helper the rename gate calls \
         with the same position: the specifier question is asked from the \
         position, like the qualified-chain refusal beside it, because a \
         specifier the snapshot cannot resolve answers no anchor at all",
    ),
    (
        "contextual.rs",
        1,
        "the contextual object-key definition entry takes the request position \
         because the key's own occurrence is decided from the caret (the \
         contextual navigation family)",
    ),
    (
        "tokens.rs",
        1,
        "the memo's position -> offset conversion, beside the one lex site",
    ),
    (
        "targets.rs",
        4,
        "the shared declaration/typeDefinition/implementation target query \
         () receives the request position at its one entry and at the \
         three per-kind readers it dispatches to; the caret entry itself stays \
         anchor.rs's",
    ),
];

/// The three semantic axes' registries (`R2-FEATURE-NAV-SPLIT`, task N4), as
/// `(module, registry, clause enum, length)`. Each axis's entry walks its
/// registry in order and asks the clause's reader, so a new shape is a new
/// variant, a new `reader()` arm, a new walk arm — and an explicit edit of this
/// literal.
///
/// The clause enum's **variant count** is checked against the length too, and
/// that half is not redundant: a variant added with its `reader()` arm and its
/// walk arm but left out of the registry array would leave every pin here
/// green — the only signal would be rustc's unconstructed-variant `dead_code`
/// warning, which disappears the moment the variant is constructed anywhere. A
/// variant the registry does not list is a
/// shape the walk can never ask, which is precisely the silent decay this pin
/// exists to stop.
const AXIS_REGISTRIES: &[(&str, &str, &str, usize)] = &[
    (
        "navigation/proof.rs",
        "RECEIVER_CLAUSES",
        "ReceiverClause",
        9,
    ),
    (
        "navigation/identity.rs",
        "TYPE_BODY_CLAUSES",
        "TypeBodyClause",
        8,
    ),
    (
        "navigation/spelling.rs",
        "SPELLING_CLAUSES",
        "SpellingClause",
        5,
    ),
];

#[test]
fn the_feature_layer_lexes_and_converts_positions_only_in_the_caret_entry() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut violations = Vec::new();
    let mut matched: Vec<String> = Vec::new();
    for (relative, code) in production_sources(&root) {
        if relative == CARET_ENTRY {
            continue;
        }
        let sites = caret_sites(&code);
        if sites.is_empty() {
            continue;
        }
        match CARET_EXEMPT
            .iter()
            .find(|(exempt, _)| *exempt == relative.as_str())
        {
            Some((exempt, task)) => matched.push(format!("{exempt} ({task})")),
            None => violations.extend(
                sites
                    .into_iter()
                    .map(|(line, shape)| format!("src/features/{relative}:{line}: {shape}")),
            ),
        }
    }
    assert!(
        violations.is_empty(),
        "`caret.rs` is the only module of `features/` that may lex or convert \
         positions (R2-CARET-SINGLE-ENTRY); these sites are not in the ledger: {violations:?}"
    );
    let mut expected: Vec<String> = CARET_EXEMPT
        .iter()
        .map(|(exempt, task)| format!("{exempt} ({task})"))
        .collect();
    expected.sort();
    matched.sort();
    assert_eq!(
        matched, expected,
        "a caret exemption no longer matches a site: delete the stale ledger entry \
         instead of leaving it (R2-CARET-SINGLE-ENTRY)"
    );
}

#[test]
fn the_lower_layers_name_no_protocol_type() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    let mut matched: Vec<String> = Vec::new();
    for layer in LOWER_LAYERS {
        for (relative, code) in production_sources(&root.join(layer)) {
            let sites = protocol_sites(&code);
            if sites.is_empty() {
                continue;
            }
            let path = format!("{layer}/{relative}");
            match PROTOCOL_EXEMPT
                .iter()
                .find(|(exempt, _)| *exempt == path.as_str())
            {
                Some((exempt, task)) => matched.push(format!("{exempt} ({task})")),
                None => violations.extend(
                    sites
                        .into_iter()
                        .map(|line| format!("src/{path}:{line}: lsp_types")),
                ),
            }
        }
    }
    assert!(
        violations.is_empty(),
        "no module of analysis/syntax/resolution/base_db/project may name \
         `lsp_types` (R2-FEATURES-LSP-PROJECTION): {violations:?}"
    );
    let mut expected: Vec<String> = PROTOCOL_EXEMPT
        .iter()
        .map(|(exempt, task)| format!("{exempt} ({task})"))
        .collect();
    expected.sort();
    matched.sort();
    assert_eq!(
        matched, expected,
        "a protocol exemption no longer matches a site: delete the stale ledger entry \
         instead of leaving it (R2-FEATURES-LSP-PROJECTION)"
    );
}

#[test]
fn the_feature_layer_builds_its_module_graph_in_one_place() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut sites: Vec<(String, usize)> = Vec::new();
    for (relative, code) in production_sources(&root) {
        let count = code.matches("ModuleGraph::new").count();
        if count > 0 {
            sites.push((relative, count));
        }
    }
    let found: Vec<(String, usize)> = sites
        .iter()
        .map(|(file, count)| (file.clone(), *count))
        .collect();
    let expected: Vec<(String, usize)> = FEATURE_GRAPH_SITES
        .iter()
        .map(|(file, count)| ((*file).to_string(), *count))
        .collect();
    assert_eq!(
        found, expected,
        "the feature layer's `ModuleGraph::new` sites are a pinned ledger \
         (R2-REQUEST-CONTEXT): a request holds one request context, whose \
         navigation core owns the graph"
    );
}

/// A feature never opens the binder or a second facade.
///
/// The per-request facade owns both: `RequestContext::semantics`
/// answers scope questions from the request session, and `Semantics::new`
/// would build a graph the request already holds. The scan is textual over
/// production sources, with comments and in-file tests stripped, like the
/// other guards here.
#[test]
fn a_feature_opens_neither_the_binder_nor_a_second_facade() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut violations = Vec::new();
    for (relative, code) in production_sources(&root) {
        for (line, text) in code.lines().enumerate() {
            if text.contains("bind_parsed(")
                || text.contains("Semantics::new(")
                || text.contains("SdkSurface::new(")
            {
                violations.push(format!("src/features/{relative}:{}: {text}", line + 1));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "a feature must ask the request's semantic facade, not open the binder, \
         a second facade or a bare SDK surface (): {violations:?}"
    );
}

/// The direct `snapshot.semantics()` sites are a pinned ledger.
#[test]
fn the_feature_layer_direct_snapshot_facade_sites_are_a_pinned_ledger() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut found: Vec<(String, usize)> = Vec::new();
    for (relative, code) in production_sources(&root) {
        let count = code.matches("snapshot.semantics()").count();
        if count > 0 {
            found.push((relative, count));
        }
    }
    let mut expected: Vec<(String, usize)> = FEATURE_DIRECT_SEMANTICS_SITES
        .iter()
        .map(|(file, count, _)| ((*file).to_string(), *count))
        .collect();
    found.sort();
    expected.sort();
    assert_eq!(
        found, expected,
        "a feature must ask RequestContext::semantics(), not construct a direct \
         snapshot facade (): the remaining S1 sites are pinned with their \
         owning slice"
    );
}

/// The semantic facade is declared once, in the analysis layer.
#[test]
fn the_semantic_facade_is_declared_only_in_the_analysis_layer() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut declarations: Vec<String> = Vec::new();
    for (relative, code) in production_sources(&root) {
        if code.contains("pub struct Semantics") {
            declarations.push(relative);
        }
    }
    assert_eq!(
        declarations,
        vec![SEMANTICS_DECLARATION.to_string()],
        "the semantic facade is declared once, in `analysis` (): the feature layer consumes \
         it and may not grow a second facade"
    );
}

/// The scanner's own contract: comments and `#[cfg(test)]` items are blanked
/// (newlines kept), and the call-shape match respects identifier boundaries and
/// argument shapes.
#[test]
fn the_scan_reads_code_not_prose_or_fixtures() {
    let code = blank_tests_and_comments(
        "// lex(text) in a comment\n\
         /// `line_index().offset(text, position)` in a doc comment\n\
         /* .position(x) in a block comment */\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn fixture() { let text = \"lex(text)\"; assert!(!text.is_empty()); }\n\
         }\n\
         fn production() -> usize {\n\
             let _ = complex(1);\n\
             caret.offset();\n\
             items.iter().position(|token| token.range == range);\n\
             0\n\
         }\n",
    );
    assert!(
        caret_sites(&code).is_empty(),
        "prose, fixtures, a `complex(` call, `Caret::offset()` and `Iterator::position` \
         are not conversion sites"
    );
    let mutating = blank_tests_and_comments(
        "fn production() {\n    let offset = doc.line_index().offset(text, position);\n}\n",
    );
    assert_eq!(caret_sites(&mutating), vec![(2, ".offset(")]);
    let lexing = blank_tests_and_comments("fn production() { let tokens = lex(text).tokens; }\n");
    assert_eq!(caret_sites(&lexing), vec![(1, "lex(")]);
    let protocol = blank_tests_and_comments(
        "// lsp_types in a comment\n#[cfg(test)] mod t { use lsp_types::Range; }\n\
         fn production() -> lsp_types::Range { todo!() }\n",
    );
    assert_eq!(protocol_sites(&protocol), vec![3]);
}

/// The navigation family's own shape: its module count and its per-file line
/// ceiling (`R2-FEATURE-NAV-SPLIT`). The one file `R2-FEATURE-NAV-SPLIT` split
/// was 8,320 lines; a module of this family may not grow past
/// [`NAVIGATION_FILE_CEILING`], so the split cannot be undone one edit at a
/// time.
#[test]
fn the_navigation_family_stays_a_module_family() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features/navigation");
    let modules = rust_sources(&root);
    let mut too_long: Vec<(String, usize)> = Vec::new();
    for path in &modules {
        let name = path
            .strip_prefix(&root)
            .expect("family-relative")
            .to_string_lossy()
            .replace('\\', "/");
        let lines = std::fs::read_to_string(path)
            .expect("source file")
            .lines()
            .count();
        if lines > NAVIGATION_FILE_CEILING {
            too_long.push((name, lines));
        }
    }
    assert!(
        too_long.is_empty(),
        "no module of `features/navigation/**` may exceed \
         {NAVIGATION_FILE_CEILING} lines (R2-FEATURE-NAV-SPLIT): {too_long:?}"
    );
    assert_eq!(
        modules.len(),
        NAVIGATION_MODULES,
        "the navigation family's module count is a pinned literal \
         (R2-FEATURE-NAV-SPLIT): the family is a module family, not one file"
    );
}

/// The navigation family names no **protocol coordinate** in its model or its
/// answers (task N3): no module of it builds or stores an `lsp_types::Location`
/// or `lsp_types::Range` — that projection is `lsp_projection.rs`'s — and the
/// only `lsp_types::Position` sites are the recorded entries of
/// [`NAVIGATION_POSITION`], each of which **receives** the request's position.
#[test]
fn the_navigation_family_answers_in_its_own_coordinates() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features/navigation");
    let mut coordinates: Vec<String> = Vec::new();
    let mut positions: Vec<String> = Vec::new();
    for (relative, code) in production_sources(&root) {
        for (index, line) in code.lines().enumerate() {
            for shape in [
                "lsp_types::Location",
                "lsp_types::Range",
                // The bare tokens too: a group import of either would walk
                // through a qualified-spelling-only scan.
                "Location",
                "Range",
            ] {
                if contains_token(line, shape) {
                    coordinates.push(format!(
                        "src/features/navigation/{relative}:{}: {shape}",
                        index + 1
                    ));
                }
            }
            if contains_token(line, "lsp_types::Position") {
                positions.push(relative.clone());
            }
        }
    }
    assert!(
        coordinates.is_empty(),
        "the navigation family answers in the crate's own coordinates and the \
         protocol `Location` is built only at the adapter edge \
         (features/lsp_projection.rs): {coordinates:?}"
    );
    positions.sort();
    let mut found: Vec<(String, usize, String)> = Vec::new();
    for file in positions {
        let reason = NAVIGATION_POSITION
            .iter()
            .find(|(exempt, _, _)| *exempt == file.as_str())
            .map(|(_, _, reason)| *reason)
            .unwrap_or("(not in the ledger)");
        let key = format!("navigation/{file}");
        match found.last_mut() {
            Some((last, count, _)) if *last == key => *count += 1,
            _ => found.push((key, 1, reason.to_string())),
        }
    }
    let mut expected: Vec<(String, usize, String)> = NAVIGATION_POSITION
        .iter()
        .map(|(file, count, reason)| (format!("navigation/{file}"), *count, (*reason).to_string()))
        .collect();
    expected.sort();
    found.sort();
    assert_eq!(
        found, expected,
        "the navigation family's `lsp_types::Position` sites are a pinned ledger \
         of (file, count) pairs (R2-FEATURE-NAV-SPLIT): a stale entry must be \
         deleted, and a new site in a ledgered file is an explicit edit of the \
         count"
    );
}

/// The three semantic axes are enumerable: each entry walks its registry, and
/// each registry's length is a pinned literal (task N4), so adding a shape is an
/// explicit edit here as well as in the registry.
#[test]
fn the_semantic_axes_registries_are_the_pinned_lengths() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut found: Vec<(String, String, usize)> = Vec::new();
    let mut variant_mismatches: Vec<String> = Vec::new();
    for (file, registry, clause, _) in AXIS_REGISTRIES {
        let path = root.join(file);
        let code = std::fs::read_to_string(&path).expect("registry module");
        let blanked = blank_tests_and_comments(&code);
        let length = registry_entries(&blanked, registry)
            .unwrap_or_else(|| panic!("{file} declares no `{registry}` literal"));
        found.push(((*file).to_string(), (*registry).to_string(), length));
        let variants = enum_variants(&blanked, clause)
            .unwrap_or_else(|| panic!("{file} declares no `enum {clause}`"));
        if variants != length {
            variant_mismatches.push(format!(
                "{file}: `{clause}` declares {variants} variants but `{registry}` lists {length} \
                 — a variant the registry omits is a shape the axis's entry can never ask"
            ));
        }
    }
    assert!(
        variant_mismatches.is_empty(),
        "each axis's clause enum and its registry must name the same shapes \
         (R2-FEATURE-NAV-SPLIT, task N4):\n{variant_mismatches:#?}"
    );
    let expected: Vec<(String, String, usize)> = AXIS_REGISTRIES
        .iter()
        .map(|(file, registry, _, length)| ((*file).to_string(), (*registry).to_string(), *length))
        .collect();
    assert_eq!(
        found, expected,
        "each semantic axis's registry is the axis's enumerable form \
         (R2-FEATURE-NAV-SPLIT, task N4): its length is a pinned literal, so a \
         new shape is an explicit edit"
    );
}

/// How many unit variants the `enum <name>` declaration in `code` declares, or
/// `None` when the file declares no such enum. A variant is a line that is
/// nothing but a capitalised identifier and a comma at the body's indent — the
/// shape every clause enum in this family uses — so the count is over the
/// *declaration*, not over the spellings the rest of the file happens to use.
fn enum_variants(code: &str, name: &str) -> Option<usize> {
    let declaration = format!("enum {name} {{");
    let body = code.split_once(&declaration)?.1;
    let body = body.split_once("\n}")?.0;
    Some(
        body.lines()
            .filter(|line| {
                let trimmed = line.trim();
                trimmed.ends_with(',')
                    && trimmed
                        .trim_end_matches(',')
                        .chars()
                        .next()
                        .is_some_and(|first| first.is_ascii_uppercase())
                    && trimmed
                        .trim_end_matches(',')
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric() || character == '_')
            })
            .count(),
    )
}

/// The registry counter's own contract: it reads the array literal of the named
/// const, and nothing else in the file.
#[test]
fn the_registry_counter_reads_one_array_literal() {
    let source = "pub(super) const A_CLAUSES: &[A] = &[\n    A::One,\n    A::Two,\n];\n\
                  pub(super) const OTHER: &[A] = &[\n    A::One,\n];\n";
    assert_eq!(registry_entries(source, "A_CLAUSES"), Some(2));
    assert_eq!(registry_entries(source, "OTHER"), Some(1));
    assert_eq!(registry_entries(source, "MISSING"), None);
    // A trailing comment on the array's own line, and a one-line literal.
    assert_eq!(
        registry_entries("const B: &[A] = &[A::One, A::Two];\n", "B"),
        Some(2)
    );
}

/// The number of entries in the array literal of the const `registry`, or `None`
/// when the file declares no such const. An entry is a path-qualified variant
/// (`ReceiverClause::ValueFlow`), counted up to the `]` that closes the literal,
/// so a one-entry-per-line literal and a one-line literal both count as written.
fn registry_entries(code: &str, registry: &str) -> Option<usize> {
    let declaration = format!("const {registry}:");
    let mut lines = code.lines().skip_while(|line| !line.contains(&declaration));
    let mut rest = lines.next()?.split_once("= &[").map(|(_, rest)| rest)?;
    let mut entries = 0usize;
    loop {
        match rest.split_once(']') {
            Some((before, _)) => return Some(entries + before.matches("::").count()),
            None => entries += rest.matches("::").count(),
        }
        rest = lines.next()?;
    }
}

/// The conversion and lexing sites of one source: `(line, shape)` per hit.
fn caret_sites(code: &str) -> Vec<(usize, &'static str)> {
    let mut out = Vec::new();
    for (index, line) in code.lines().enumerate() {
        if call_shape(line, "lex") {
            out.push((index + 1, "lex("));
        }
        if method_shape(line, "offset") {
            out.push((index + 1, ".offset("));
        }
        if method_shape(line, "position") {
            out.push((index + 1, ".position("));
        }
    }
    out
}

/// The line numbers of one source that name `lsp_types`.
fn protocol_sites(code: &str) -> Vec<usize> {
    code.lines()
        .enumerate()
        .filter(|(_, line)| contains_token(line, "lsp_types"))
        .map(|(index, _)| index + 1)
        .collect()
}

/// Whether `line` calls the free function `name`: the name bounded by
/// non-identifier characters and followed by `(`.
fn call_shape(line: &str, name: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = line[from..].find(name) {
        let at = from + offset;
        if !preceded_by_identifier_char(line, at) && after_paren(line, at + name.len()) {
            return true;
        }
        from = at + name.len();
    }
    false
}

/// Whether `line` calls the method `name` **with arguments**:
/// `.name(` whose next non-space character is neither `)` (a no-argument
/// accessor such as `Caret::offset()`) nor `|` (`Iterator::position`'s
/// closure).
fn method_shape(line: &str, name: &str) -> bool {
    let needle = format!(".{name}(");
    let mut from = 0;
    while let Some(offset) = line[from..].find(&needle) {
        let at = from + offset + needle.len();
        match line[at..]
            .chars()
            .find(|character| !character.is_whitespace())
        {
            Some(')') | Some('|') | None => {}
            Some(_) => return true,
        }
        from = at;
    }
    false
}

/// Whether the `(` at `at` closes a call: the character is a `(`.
fn after_paren(line: &str, at: usize) -> bool {
    line[at..].starts_with('(')
}

fn preceded_by_identifier_char(line: &str, at: usize) -> bool {
    line[..at]
        .chars()
        .next_back()
        .is_some_and(is_identifier_char)
}

/// Every `.rs` file under `dir` with its source text, as `(relative path,
/// code)` pairs; comments and `#[cfg(test)]` items are blanked.
fn production_sources(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for path in rust_sources(dir) {
        let relative = path
            .strip_prefix(dir)
            .expect("crate-relative")
            .to_string_lossy()
            .replace('\\', "/");
        let source = arkts_lsp_test_support::source_scan::source_code(&path).expect("source file");
        out.push((relative, source.code().to_string()));
    }
    out
}

fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("source directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                stack.push(entry);
            } else if entry.extension().is_some_and(|extension| extension == "rs") {
                out.push(entry);
            }
        }
    }
    out.sort();
    out
}

/// The source with every comment, string body and `#[cfg(test)]` item blanked
/// out; newlines are kept so the result can still be read line by line.
///
/// The implementation is shared (`R2-TEST-SOURCE-SCAN-SHARED`): this guard, the
/// structure guard and the API ledger all normalize source the same way, so a
/// fix to one scanner cannot leave the others reading prose as code. The
/// contract and its limits are documented on the shared function.
fn blank_tests_and_comments(source: &str) -> String {
    arkts_lsp_test_support::source_scan::blank_tests_and_comments(source)
}

/// Whether `haystack` contains `token` bounded by non-identifier characters, so
/// `my_lsp_types_helper` is not `lsp_types`.
fn contains_token(haystack: &str, token: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(token) {
        let at = from + offset;
        let starts_a_word = !preceded_by_identifier_char(haystack, at);
        let ends_a_word = haystack[at + token.len()..]
            .chars()
            .next()
            .is_none_or(|next| !is_identifier_char(next));
        if starts_a_word && ends_a_word {
            return true;
        }
        from = at + token.len();
    }
    false
}

fn is_identifier_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

// ------------------------------------------------ the SDK ambient surface

/// The one production module that owns the SDK's ambient **layout**: the area
/// names, the declaration suffixes and the ownership predicate
/// (`R0-AMBIENT-LAYOUT-SINGLE-SOURCE`).
const SDK_LAYOUT_OWNER: &str = "resolution/sdk.rs";

/// The one production module that owns the ambient **declaration-name
/// extraction**.
const AMBIENT_NAME_OWNER: &str = "resolution/ambient/scan.rs";

/// The modules that may **forward** the layout's one ownership rule to its
/// owner without re-deciding it: the pair is the module and the delegation call
/// its body must spell. A forwarder is not a second rule — the guard asserts
/// the body really delegates — and pinning the pair means a forwarder that
/// grows its own layout logic is an explicit edit here.
const SDK_LAYOUT_DELEGATES: &[(&str, &str)] = &[(
    "analysis/module_graph.rs",
    "self.snapshot.sdk.is_ambient_declaration",
)];

/// The layout constants whose names must not be re-spelled anywhere else: a
/// second spelling is exactly the duplication this invariant forbids, and the
/// identifiers are narrow enough that a legitimate use of the English word
/// "component" elsewhere does not trip the guard.
const SDK_LAYOUT_CONSTANTS: &[&str] = &[
    "DECL_SUFFIXES",
    "COMPONENT_AREA",
    "API_GLOBAL_AREA",
    "DECL_AREAS",
    "KITS_AREA",
];

#[test]
fn the_sdk_ambient_surface_has_one_layout_owner_and_one_name_owner() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut layout_definitions: Vec<String> = Vec::new();
    let mut undeligated: Vec<String> = Vec::new();
    let mut name_definitions: Vec<String> = Vec::new();
    let mut layout_spellings: Vec<String> = Vec::new();
    let mut analysis_file_list_readers: Vec<String> = Vec::new();
    for (relative, code) in production_sources(&root) {
        if code.contains("fn is_ambient_declaration") {
            layout_definitions.push(relative.clone());
            let delegates = SDK_LAYOUT_DELEGATES
                .iter()
                .any(|(module, call)| *module == relative.as_str() && code.contains(call));
            if relative != SDK_LAYOUT_OWNER && !delegates {
                undeligated.push(relative.clone());
            }
        }
        if code.contains("fn declared_ambient_names") {
            name_definitions.push(relative.clone());
        }
        if relative != SDK_LAYOUT_OWNER
            && SDK_LAYOUT_CONSTANTS
                .iter()
                .any(|constant| contains_token(&code, constant))
        {
            layout_spellings.push(relative.clone());
        }
        if relative.starts_with("analysis/") && contains_token(&code, "ambient_files") {
            analysis_file_list_readers.push(relative);
        }
    }
    let mut expected_layout_sites = vec![
        SDK_LAYOUT_OWNER.to_string(),
        SDK_LAYOUT_DELEGATES[0].0.to_string(),
    ];
    expected_layout_sites.sort();
    layout_definitions.sort();
    assert_eq!(
        layout_definitions, expected_layout_sites,
        "`is_ambient_declaration` is defined once as the rule and once as the \
         ledgered forwarder; any other definition (or none) is the duplication \
         R0-AMBIENT-LAYOUT-SINGLE-SOURCE removed"
    );
    assert!(
        undeligated.is_empty(),
        "these modules define an ambient ownership rule that does not merely \
         forward `SdkModel::is_ambient_declaration`: {undeligated:?}"
    );
    assert_eq!(
        name_definitions,
        vec![AMBIENT_NAME_OWNER.to_string()],
        "the ambient declaration-name extractor is defined once"
    );
    assert!(
        layout_spellings.is_empty(),
        "these modules re-spell the SDK's ambient layout instead of asking \
         `SdkModel` for it: {layout_spellings:?}"
    );
    assert!(
        analysis_file_list_readers.is_empty(),
        "the analysis layer must read the derived ambient index, never the \
         layout's raw file list: {analysis_file_list_readers:?}"
    );
}

// -------------------------------------- the SDK surface module boundaries

/// The split `analysis/sdk_surface/**` and `resolution/ambient/**` modules keep
/// their responsibilities: the surface **type parser** and **renderer** read no
/// snapshot, module graph or provider, the resolver may read the query entries,
/// and no production ambient module reaches into `features`/`server`.
///
/// This is the guard that stops both modules from collapsing back into one
/// mixed-responsibility file: it pins the file split itself, not only the
/// dependency direction.
#[test]
fn the_sdk_surface_and_ambient_modules_keep_their_responsibilities() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let sources = production_sources(&root);
    let find = |wanted: &str| -> Option<&str> {
        sources
            .iter()
            .find(|(relative, _)| relative == wanted)
            .map(|(_, code)| code.as_str())
    };

    for required in [
        "analysis/sdk_surface/mod.rs",
        "analysis/sdk_surface/model.rs",
        "analysis/sdk_surface/type_parser.rs",
        "analysis/sdk_surface/members.rs",
        "analysis/sdk_surface/render.rs",
        "resolution/ambient/mod.rs",
        "resolution/ambient/model.rs",
        "resolution/ambient/scan.rs",
        "resolution/ambient/reexport.rs",
        "resolution/ambient/heritage.rs",
    ] {
        assert!(
            find(required).is_some(),
            "the split module must exist: {required}"
        );
    }
    for collapsed in ["analysis/sdk_surface.rs", "resolution/ambient.rs"] {
        assert!(
            find(collapsed).is_none(),
            "the mixed-responsibility file must not come back: {collapsed}"
        );
    }

    // The pure halves of the surface: no snapshot, no module graph, no provider.
    for pure in [
        "analysis/sdk_surface/type_parser.rs",
        "analysis/sdk_surface/render.rs",
    ] {
        let code = find(pure).expect("the pure module exists");
        for forbidden in [
            "AnalysisSnapshot",
            "ModuleGraph",
            "LoadedModule",
            "provider",
            "snapshot",
        ] {
            assert!(
                !contains_token(code, forbidden),
                "{pure} must not mention `{forbidden}`: the type parser and the \
                 renderer are pure"
            );
        }
        assert!(
            !code.contains("std::fs") && !code.contains("crate::features"),
            "{pure} must not reach the filesystem or a feature"
        );
    }

    // `resolution` never depends on `analysis`, `features` or `server`.
    for (relative, code) in &sources {
        if !relative.starts_with("resolution/ambient/") {
            continue;
        }
        assert!(
            !code.contains("crate::features") && !code.contains("crate::server"),
            "{relative} must not depend on features/server"
        );
    }
}

/// **One declaration-head vocabulary.** The words a declaration head may spell
/// before its own name — the accessor keywords `get`/`set` included, `export`
/// and `in` excluded — are defined once, in
/// `arkts-syntax`'s `member_head.rs::is_declaration_modifier` ( moved
/// it there with the parser), and both readers
/// (`analysis/receiver.rs`'s `async` walk and `features/navigation/tokens.rs`'s
/// member-side walk) import it through the `crate::syntax` facade. Before issue
///  the third copy lived in `analysis/receiver.rs`, so this scan is what
/// makes "one word list" true for that question: a re-declared table in either
/// consumer reddens it.
#[test]
fn the_declaration_head_vocabulary_has_one_definition() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let syntax_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../syntax/src");
    let mut definitions = Vec::new();
    for (relative, code) in production_sources(&syntax_src) {
        if code.contains("fn is_declaration_modifier(") {
            definitions.push(format!("arkts-syntax/src/{relative}"));
        }
    }
    for (relative, code) in production_sources(&src) {
        if code.contains("fn is_declaration_modifier(") {
            definitions.push(format!("src/{relative}"));
        }
    }
    assert_eq!(
        definitions,
        vec!["arkts-syntax/src/member_head.rs".to_string()],
        "the declaration-head vocabulary is defined in exactly one module of \
         the syntax crate; the language server only re-exports it"
    );
    // The consumers may only reach it by import: the two modules that used to
    // own a copy must not spell a `fn` of that name again.
    for consumer in ["analysis/receiver.rs", "features/navigation/tokens.rs"] {
        let code = production_sources(&src)
            .into_iter()
            .find(|(relative, _)| relative == consumer)
            .map(|(_, code)| code)
            .unwrap_or_else(|| panic!("{consumer} is a production source"));
        assert!(
            !code.contains("fn is_declaration_modifier("),
            "{consumer} must import the shared vocabulary, not define one"
        );
    }
}

/// **One syntax implementation.** moved the lexer, parser, CST and
/// typed AST into `arkts-syntax`; `src/syntax/` is now only the compatibility
/// facade plus the one seam that must stay here (the incremental reparse, which
/// is driven by the edit pipeline and accounts parses in this crate's metrics).
/// A second `lexer`/`parser`/`green` module under `src/syntax/` would be a
/// second implementation, so the file set is pinned and the facade must name
/// the shared crate.
#[test]
fn the_syntax_layer_re_exports_the_shared_crate_instead_of_a_second_copy() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/syntax");
    let files: Vec<String> = production_sources(&src)
        .into_iter()
        .map(|(relative, _)| relative)
        .collect();
    assert_eq!(
        files,
        vec!["incremental.rs".to_string(), "mod.rs".to_string()],
        "src/syntax holds the incremental seam and the facade only: a lexer, \
         parser, CST or typed-AST module here would be a second implementation"
    );
    let facade = production_sources(&src)
        .into_iter()
        .find(|(relative, _)| relative == "mod.rs")
        .map(|(_, code)| code)
        .expect("the facade exists");
    assert!(
        facade.contains("pub use arkts_syntax::"),
        "the facade must re-export the shared syntax crate"
    );
    for duplicated in [
        "pub mod lexer",
        "pub mod parser",
        "pub mod green",
        "pub mod ast",
        "pub mod typed_ast",
        "pub mod kind",
        "pub mod tree",
    ] {
        assert!(
            !facade.contains(duplicated),
            "`{duplicated}` would declare a second syntax module in the server"
        );
    }
    assert!(
        !facade.contains("fn sink_file(") && !facade.contains("fn lex("),
        "the facade must not carry a parser or lexer entry point of its own"
    );
}

/// What the capability layer may **not** name: the session's own machinery.
/// `features::routing` is the pure owner of document ownership, capability
/// policy and result assembly, and it sits in the same tree as the
/// other pure queries, so the pin covers `src/features/**`.
///
/// Each entry is a token with the reason it is refused. The scan reads code
/// only (comments and `#[cfg(test)]` items are blanked), so a doc link to the
/// dispatcher — which the module docs do carry — is not a dependency.
///
/// IO is deliberately **not** listed here: `tests/database/no_query_io.rs`
/// already pins that `src/features/**` production code touches no filesystem,
/// process or boundary convenience, and one rule with two owners is the
/// duplication this file exists to prevent. This guard adds only the half that
/// rule cannot see — a dependency on the session that *owns* the snapshot.
const FEATURE_SESSION_SPELLINGS: &[(&str, &str)] = &[
    (
        "crate::server",
        "the session layer (dispatch, pool, lifecycle)",
    ),
    ("lsp_server", "the JSON-RPC connection"),
    ("Connection", "the session's connection"),
    ("TaskPool", "the session's worker pool"),
    ("Cancellation", "the session's cancellation registry"),
    ("ServerState", "the mutable session state owner"),
];

/// The capability layer asks the snapshot and the request's typed params only.
///
///  moved `textDocument/diagnostic`'s routing, policy and report
/// assembly out of `server::dispatch` into `features::routing`. That split only
/// holds while the destination cannot reach back: a feature that opened a
/// `Connection`, spawned on the `TaskPool`, read a `Cancellation` or took a
/// mutable `ServerState` would be a session component again, and the pure
/// compute would no longer be testable without a session. The frozen
/// `AnalysisSnapshot` is the only input (the IO half of that statement is
/// `no_query_io`'s).
#[test]
fn the_capability_routing_layer_is_pure() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/features");
    let mut violations = Vec::new();
    for (relative, code) in production_sources(&root) {
        for (line_index, line) in code.lines().enumerate() {
            for (spelling, reason) in FEATURE_SESSION_SPELLINGS {
                if contains_token(line, spelling) {
                    violations.push(format!(
                        "src/features/{relative}:{}: `{spelling}` is {reason}",
                        line_index + 1
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "the capability layer is pure: no session machinery () — {violations:?}"
    );
    // The owner this pin exists for really is in the scanned tree, and still
    // declares the entry the dispatcher calls: a renamed or moved module would
    // otherwise leave the scan green and empty.
    let owner = production_sources(&root)
        .into_iter()
        .find(|(relative, _)| relative == "routing.rs")
        .map(|(_, code)| code)
        .expect("features/routing.rs is the capability routing owner");
    for entry in [
        "pub fn pull_document_diagnostics",
        "pub fn document_definition",
        "pub fn document_hover",
        "pub fn document_completion",
        "pub fn document_semantic_tokens",
        "pub fn workspace_diagnostic_report",
        "pub fn document_code_actions",
        "pub fn document_highlights",
        "pub fn document_outline",
        "pub fn document_folding_ranges",
        "pub fn document_formatting",
        "pub fn document_range_formatting",
        "pub fn document_references",
        "pub fn document_prepare_rename",
        "pub fn document_rename",
        "pub fn document_signature_help",
        "pub fn resolve_completion_item",
        "pub fn document_inlay_hints",
        "pub fn resolve_inlay_hint",
    ] {
        assert!(
            owner.contains(entry),
            "the scanned owner must still declare the entry the pin protects: `{entry}`"
        );
    }
}

/// Every routed capability is called through `features::routing`: the session
/// layer neither re-derives the document-kind gate nor reaches past the owner
/// to a semantic feature. The semantic-token protocol answers moved into their
/// own session module (`server/semantic_tokens`) for cache, so this
/// pin reads both files: the answers still call `routing`, and the classifier
/// entry is still reached only through the routing owner.
#[test]
fn the_session_dispatcher_routes_the_capabilities() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server");
    let mut code = String::new();
    for name in ["dispatch.rs", "semantic_tokens.rs"] {
        let path = root.join(name);
        let source = arkts_lsp_test_support::source_scan::source_code(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        code.push_str(source.code());
        code.push('\n');
    }
    for entry in [
        "routing::document_code_actions",
        "routing::document_highlights",
        "routing::document_outline",
        "routing::document_folding_ranges",
        "routing::document_formatting",
        "routing::document_range_formatting",
        "routing::document_references",
        "routing::document_prepare_rename",
        "routing::document_rename",
        "routing::document_signature_help",
        "routing::resolve_completion_item",
        // The two inlay-hint entries: the session must ask the
        // routing owner for the document-kind policy, not the feature module.
        "routing::document_inlay_hints",
        "routing::resolve_inlay_hint",
        // The two semantic-token routing entries: full and range
        // share the document-ownership policy, so both must be asked through
        // the owner rather than re-decided here.
        "routing::document_semantic_tokens",
        "routing::document_semantic_tokens_range",
    ] {
        assert!(
            contains_token(&code, entry),
            "the session layer must call the routing entry `{entry}`"
        );
    }
    for inline in [
        "features::code_action::code_actions",
        "features::highlight::document_highlight",
        "features::document_symbol::document_symbols",
        // The dispatcher used the `features` re-export, not the owner module
        // path, so both spellings must be refused.
        "features::document_symbols",
        "features::folding::folding_ranges",
        "features::folding_ranges",
        "features::format::format_document",
        "features::format::format_range",
        "features::references::references",
        "features::references::references_with_posting",
        "features::rename::prepare_rename",
        "features::rename::rename",
        "features::rename::rename_with_posting",
        "features::signature_help::signature_help",
        "features::completion::resolve",
        "features::inlay_hints::document_inlay_hints",
        "features::inlay_hints::resolve_inlay_hint",
        // The full classifier is routing's to call: the session module may
        // decode and diff an answer, but never re-run the document policy.
        "features::semantic_tokens::semantic_tokens",
    ] {
        assert!(
            !contains_token(&code, inline),
            "the session layer must not call the capability owner `{inline}` directly"
        );
    }
}
