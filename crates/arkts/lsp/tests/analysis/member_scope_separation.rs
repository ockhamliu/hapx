//! Module-scope and member-scope separation in the occurrence scan
//! (`R0-MEMBER-OCCURRENCE-SCOPE` / `R0-CLASSEXPR-MEMBER-OCCURRENCE`).
//!
//! Before this slice the occurrence scan answered one question for every
//! same-named token of a file: *which lexical declaration does the token see?*
//! A type body's member is no lexical binding, so the scan fell through to the
//! file-wide document-symbol fallback, which matches a member by name and
//! declaration space alone. Consequences, all reproduced below at the pre-fix
//! revision:
//!
//! * **F4 — module scope and member scope merged.** Renaming a module-level
//!   declaration rewrote a same-named class member's declaration token and its
//!   property uses (`new C().pick()`, `obj.route`), and an object literal's
//!   property name joined the set as well. Two unrelated classes with a
//!   same-named method were one edit set: a rename of one class's member
//!   rewrote the other class's method and its call sites.
//! * **F3 — interface member overloads missed their own signatures.** Every
//!   member declaration token answered *the first* same-named member symbol, so
//!   the group's later signatures were not reached at all. (Class/namespace
//!   overload groups have been one identity since `R0-OVERLOAD-RENAME`; type
//!   body members had no such merge.)
//! * **Class expressions.** `const C = class { m() {} }` binds no member at
//!   all — the expression is not a declaration and its members are no document
//!   symbols — so the member name, its use and the outer binding were one set,
//!   and a class *expression* member answered nothing at its own use site.
//!
//! # Reference evidence (r551)
//!
//! Every expectation below is the reference's own answer, measured with a
//! read-only `ts.LanguageService` driver kept outside the repository
//! (`/tmp/hapx-probe-b/probe2.js`, `getRenameInfo` +
//! `findRenameLocations`, `getScriptKind -> ts.ScriptKind.ETS`, one program per
//! case so scripts cannot collide). Identity:
//!
//! ```text
//! compilerVersion 4.9.5
//! packageVersion  4.9.5-h1.AllScenario.devecostudio.r551
//! typescript.js sha256 11a4f95e1b224b76d38370dd9a0ba4b7f0ed8e007418ce6830ce4bbf066b35de
//! ```
//!
//! The answers each pin quotes were taken from that run; the committed oracle
//! baselines (blessed for `26.0.0.821` / r578) were neither read nor
//! regenerated.
//!
//! # The rule these pins lock
//!
//! A member spelling has exactly three outcomes — proved to belong to the
//! member, proved to belong elsewhere, or unprovable — and a module-level
//! symbol never pulls a member token (nor a provable property read) into its
//! edit set, exactly as a member never pulls a module-level binding in.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{
    RenameError, prepare_rename, rename, rename_requires_complete_project,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::ranges_of as edits_of;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;
use arkts_lsp_test_support::snapshot::snapshot_for;

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/workspace/project"),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "member-scope-separation".to_string(),
    })
}

// ---------------------------------------------------------------- positions

/// The ranges a rename from the caret on `needle` rewrites, ascending; empty
/// when the caret names no renamable symbol.
fn rename_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let Some(edit) = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        "renamed",
    )
    .expect("valid new name") else {
        return Vec::new();
    };
    let mut ranges: Vec<lsp_types::Range> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| edit.range)
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// The rewrite `rename` answers, as `(range, new_text)` pairs in ascending
/// range order — the exact shape the pins assert (never a count).
fn rename_edits(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> Vec<(lsp_types::Range, String)> {
    let Some(edit) = rename(
        snapshot,
        URI,
        position_of(source, needle, occurrence),
        new_name,
    )
    .expect("valid new name") else {
        return Vec::new();
    };
    let mut edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    edits
}

/// Ranges expressed as the occurrences they span, in source order — the
/// readable form for an occurrence-set assertion.
fn occurrences_of(source: &str, needle: &str, ranges: &[lsp_types::Range]) -> Vec<usize> {
    ranges
        .iter()
        .map(|range| {
            (0..)
                .find(|occurrence| range_of(source, needle, *occurrence) == *range)
                .unwrap_or_else(|| panic!("range {range:?} is no occurrence of {needle:?}"))
        })
        .collect()
}

// divergence: same signature as arkts_lsp_test_support::answers::apply_edits, but the body means something the shared one must not.
/// The source with `edits` applied, in descending range order so earlier ranges
/// stay valid: the text the client would end up with.
fn apply_edits(source: &str, edits: &[(lsp_types::Range, String)]) -> String {
    let byte_of = |position: lsp_types::Position| {
        let mut start = 0usize;
        for _ in 0..position.line {
            start = source[start..].find('\n').expect("line") + start + 1;
        }
        start + position.character as usize
    };
    let mut applied = source.to_string();
    let mut sorted = edits.to_vec();
    sorted.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    for (range, new_text) in sorted.iter().rev() {
        applied.replace_range(byte_of(range.start)..byte_of(range.end), new_text);
    }
    applied
}

fn reference_ranges(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let mut ranges: Vec<lsp_types::Range> =
        references(snapshot, URI, position_of(source, needle, occurrence), true)
            .into_iter()
            .map(|found| found.range)
            .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

fn definition_at(
    snapshot: &AnalysisSnapshot,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Location> {
    definition(snapshot, URI, position_of(source, needle, occurrence))
}

// -------------------------------------------------------------------- F4 pins

/// Two classes with a same-named method, each used through its own type.
///
/// Reference (r551, group `external_object_and_this`): each class's `move` is
/// its own symbol — `First.move` answers `[2:3, 7:23]` (its declaration token
/// and `new First().move()`), `Second.move` answers `[5:3, 8:24]`, and no caret
/// reaches the other class's pair.
const TWO_CLASSES: &str = concat!(
    "class First {\n",
    "  move(): string { return 'a'; }\n",
    "}\n",
    "class Second {\n",
    "  move(): string { return 'b'; }\n",
    "}\n",
    "const a = new First().move();\n",
    "const b = new Second().move();\n",
);

#[test]
fn two_unrelated_classes_keep_their_own_member_occurrence_sets() {
    let snapshot = snapshot_for(project(), URI, TWO_CLASSES);
    // Occurrences: First.move, Second.move, `new First.move`,
    //  `new Second.move`.
    assert_eq!(
        rename_ranges(&snapshot, TWO_CLASSES, "move", 0),
        edits_of(TWO_CLASSES, "move", &[0, 2]),
        "First.move is its own set (r551: [2:3, 7:23])"
    );
    assert_eq!(
        rename_ranges(&snapshot, TWO_CLASSES, "move", 2),
        edits_of(TWO_CLASSES, "move", &[0, 2]),
        "the First call site anchors the same set"
    );
    assert_eq!(
        rename_ranges(&snapshot, TWO_CLASSES, "move", 1),
        edits_of(TWO_CLASSES, "move", &[1, 3]),
        "Second.move is its own set (r551: [5:3, 8:24])"
    );
    assert_eq!(
        rename_ranges(&snapshot, TWO_CLASSES, "move", 3),
        edits_of(TWO_CLASSES, "move", &[1, 3]),
        "the Second call site anchors the same set"
    );
}

/// A module-level overload group beside a same-named class member and its use.
///
/// Reference (r551, group `member_vs_module_isolated`): the group's rename
/// answers `[1:10, 2:10, 3:10, 5:11]` — the three declarations and `pick(1)` —
/// and the member's answers `[4:11, 6:19]` — its declaration and
/// `new C().pick()`. Neither set contains a token of the other symbol.
const MEMBER_VS_MODULE: &str = concat!(
    "function pick(v: number): string;\n",
    "function pick(v: string): string;\n",
    "function pick(v: number | string): string { return String(v); }\n",
    "class C { pick(): string { return 'c'; } }\n",
    "const x = pick(1);\n",
    "const y = new C().pick();\n",
);

#[test]
fn a_module_rename_leaves_a_same_named_member_and_its_uses_alone() {
    let snapshot = snapshot_for(project(), URI, MEMBER_VS_MODULE);
    // Occurrences..#2 the group's declarations, the member declaration,
    //  `pick(1)`, `new C.pick`.
    assert_eq!(
        occurrences_of(
            MEMBER_VS_MODULE,
            "pick",
            &rename_ranges(&snapshot, MEMBER_VS_MODULE, "pick", 0)
        ),
        vec![0, 1, 2, 4],
        "the module group renames its own declarations and call (r551: [1:10, 2:10, 3:10, 5:11])"
    );
    assert_eq!(
        rename_edits(&snapshot, MEMBER_VS_MODULE, "pick", 4, "choose"),
        vec![
            (range_of(MEMBER_VS_MODULE, "pick", 0), "choose".to_string()),
            (range_of(MEMBER_VS_MODULE, "pick", 1), "choose".to_string()),
            (range_of(MEMBER_VS_MODULE, "pick", 2), "choose".to_string()),
            (range_of(MEMBER_VS_MODULE, "pick", 4), "choose".to_string()),
        ],
        "every edit spells the new name at an exact range"
    );
    // The reference query answers the same separation the edit set does.
    assert_eq!(
        occurrences_of(
            MEMBER_VS_MODULE,
            "pick",
            &reference_ranges(&snapshot, MEMBER_VS_MODULE, "pick", 4)
        ),
        vec![0, 1, 2, 4],
        "references from the call are the group's tokens (r551: [1:10, 2:10, 3:10, 5:11])"
    );
    assert_eq!(
        occurrences_of(
            MEMBER_VS_MODULE,
            "pick",
            &reference_ranges(&snapshot, MEMBER_VS_MODULE, "pick", 3)
        ),
        vec![3, 5],
        "references from the member are the member's tokens (r551: [4:11, 6:19])"
    );
}

#[test]
fn a_member_rename_leaves_the_module_binding_and_its_uses_alone() {
    let snapshot = snapshot_for(project(), URI, MEMBER_VS_MODULE);
    for occurrence in [3, 5] {
        assert_eq!(
            occurrences_of(
                MEMBER_VS_MODULE,
                "pick",
                &rename_ranges(&snapshot, MEMBER_VS_MODULE, "pick", occurrence)
            ),
            vec![3, 5],
            "the member's own declaration and `new C().pick()` (r551: [4:11, 6:19]) from caret #{occurrence}"
        );
    }
    assert_eq!(
        rename_edits(&snapshot, MEMBER_VS_MODULE, "pick", 3, "choose"),
        vec![
            (range_of(MEMBER_VS_MODULE, "pick", 3), "choose".to_string()),
            (range_of(MEMBER_VS_MODULE, "pick", 5), "choose".to_string()),
        ],
        "the member's edit set is exactly its two tokens"
    );
}

/// An object literal's property name and a property read of that literal.
///
/// Reference (r551, group `module_key_access_separation`): the group's rename
/// answers `[1:10, 2:10, 3:10, 6:11]` — never the key `{ route: 1 }` at 4:15 nor
/// the read `obj.route` at 5:17, which are one *property* symbol of their own
/// (`kind = property`, `[4:15, 5:17]`).
const OBJECT_KEY: &str = concat!(
    "function route(v: number): string;\n",
    "function route(v: string): string;\n",
    "function route(v: number | string): string { return String(v); }\n",
    "const obj = { route: 1 };\n",
    "const got = obj.route;\n",
    "const x = route(1);\n",
);

#[test]
fn an_object_literal_key_and_access_are_not_occurrences_of_the_module_binding() {
    let snapshot = snapshot_for(project(), URI, OBJECT_KEY);
    // Occurrences..#2 the declarations, the key, `obj.route`,
    //  the call.
    assert_eq!(
        occurrences_of(
            OBJECT_KEY,
            "route",
            &rename_ranges(&snapshot, OBJECT_KEY, "route", 0)
        ),
        vec![0, 1, 2, 5],
        "the group's own tokens only (r551: [1:10, 2:10, 3:10, 6:11])"
    );
    assert_eq!(
        rename_edits(&snapshot, OBJECT_KEY, "route", 0, "guide"),
        vec![
            (range_of(OBJECT_KEY, "route", 0), "guide".to_string()),
            (range_of(OBJECT_KEY, "route", 1), "guide".to_string()),
            (range_of(OBJECT_KEY, "route", 2), "guide".to_string()),
            (range_of(OBJECT_KEY, "route", 5), "guide".to_string()),
        ],
        "the key and the read stay spelled `route`"
    );
}

// -------------------------------------------------------------------- F3 pins

/// An interface's member overloads are one declaration group.
///
/// Reference (r551, group `interface_overload_group`): every caret — the first
/// signature, the second signature, and the call — answers `[2:3, 3:3, 6:16]`,
/// so the group is one rename however it is anchored.
const INTERFACE_OVERLOAD: &str = concat!(
    "interface Calc {\n",
    "  route(v: number): string;\n",
    "  route(v: string): string;\n",
    "}\n",
    "declare const calc: Calc;\n",
    "const x = calc.route(1);\n",
);

#[test]
fn interface_member_overloads_are_one_declaration_group() {
    let snapshot = snapshot_for(project(), URI, INTERFACE_OVERLOAD);
    for occurrence in 0..3 {
        assert_eq!(
            occurrences_of(
                INTERFACE_OVERLOAD,
                "route",
                &rename_ranges(&snapshot, INTERFACE_OVERLOAD, "route", occurrence)
            ),
            vec![0, 1, 2],
            "caret #{occurrence} answers both signatures and the call (r551: [2:3, 3:3, 6:16])"
        );
    }
    assert_eq!(
        rename_edits(&snapshot, INTERFACE_OVERLOAD, "route", 1, "guide"),
        vec![
            (
                range_of(INTERFACE_OVERLOAD, "route", 0),
                "guide".to_string()
            ),
            (
                range_of(INTERFACE_OVERLOAD, "route", 1),
                "guide".to_string()
            ),
            (
                range_of(INTERFACE_OVERLOAD, "route", 2),
                "guide".to_string()
            ),
        ],
        "the group's edit set is exact"
    );
}

/// TASK `R0-MEMBER-UNSHIELDED-ACCESS-INCONSISTENT-EDIT`. A receiver that is
/// **provably an object literal** (`const other = { run: 1 }`) is another symbol
/// — never this member, and it cannot inherit one — so `other.run` is excluded
/// from the member's set *and* from the refusal, exactly like the literal's own
/// key.
///
/// Before the fix the key was excluded (the property-name rule) while the access
/// stayed in the set (the unprovable-receiver fallback), so the edit renamed
/// `other.run` and left `{ run: 1 }` spelled `run`: applying it makes the
/// reference report `2339 Property 'renamed' does not exist on type '{ run:
/// number; }'` — an over-broad edit turned into a code-breaking one. At the
/// pre-fix baseline `0cf9323` the same caret rewrote all four tokens (over-broad
/// but self-consistent).
///
/// REFERENCE (r551, probe `/tmp/hapx-probe-b/probe2.js`, group
/// `object_literal_receiver`, zero diagnostics): the member caret answers
/// `[1:13+3, 3:28+3]` — offsets 12 and 76, the class declaration and
/// `new Box().run()` — while the key and the access are one `kind=property`
/// symbol of their own (`2:17+3, 4:24+3`, offsets 39 and 106).
const OBJECT_LITERAL_RECEIVER: &str = concat!(
    "class Box { run() {} }\n",
    "const other = { run: 1 };\n",
    "export const u = new Box().run();\n",
    "export const v = other.run;\n",
);

#[test]
fn an_object_literal_receivers_access_is_excluded_with_its_key() {
    let snapshot = snapshot_for(project(), URI, OBJECT_LITERAL_RECEIVER);
    // Occurrences: the class member, the literal's key, `new Box.run`,
    //  `other.run`.
    for caret in [0, 2] {
        assert_eq!(
            occurrences_of(
                OBJECT_LITERAL_RECEIVER,
                "run",
                &rename_ranges(&snapshot, OBJECT_LITERAL_RECEIVER, "run", caret)
            ),
            vec![0, 2],
            "caret #{caret} answers the member's own pair (r551: offsets 12, 76)"
        );
    }
    let edits = rename_edits(&snapshot, OBJECT_LITERAL_RECEIVER, "run", 0, "renamed");
    assert_eq!(
        edits,
        vec![
            (
                range_of(OBJECT_LITERAL_RECEIVER, "run", 0),
                "renamed".to_string()
            ),
            (
                range_of(OBJECT_LITERAL_RECEIVER, "run", 2),
                "renamed".to_string()
            ),
        ],
        "the exact edit set"
    );
    // The applied source keeps the literal's key and the access spelled `run`:
    // renaming both would be the reference's property symbol, renaming only the
    // access (the pre-fix answer) is the `2339` this pin forbids.
    assert_eq!(
        apply_edits(OBJECT_LITERAL_RECEIVER, &edits),
        concat!(
            "class Box { renamed() {} }\n",
            "const other = { run: 1 };\n",
            "export const u = new Box().renamed();\n",
            "export const v = other.run;\n",
        ),
        "the file still type-checks: the literal key and `other.run` keep their property"
    );
    // The property's own carets name the literal's `kind=property` symbol:
    // each answers the key and the access (r551 `{2:17+3, 4:24+3}` — offsets 39
    // and 106), never the class member and never a same-named binding.
    for caret in [1, 3] {
        assert_eq!(
            occurrences_of(
                OBJECT_LITERAL_RECEIVER,
                "run",
                &rename_ranges(&snapshot, OBJECT_LITERAL_RECEIVER, "run", caret)
            ),
            vec![1, 3],
            "the property caret #{caret} answers the key and its access"
        );
        assert_eq!(
            reference_ranges(&snapshot, OBJECT_LITERAL_RECEIVER, "run", caret),
            vec![
                range_of(OBJECT_LITERAL_RECEIVER, "run", 1),
                range_of(OBJECT_LITERAL_RECEIVER, "run", 3),
            ],
            "and it has exactly those two references"
        );
    }
}

/// The negative controls of the same rule: every **provable member use** stays
/// in the set — the body's own `this`, a declared-type receiver, a construction
/// and the class's own name.
///
/// REFERENCE (r551, probe group `member_proof_controls`): the member caret
/// answers `[2:3+3, 3:22+3, 6:20+3, 7:28+3]` — the declaration, `this.run()`,
/// `b.run()` with `b: Box`, and `new Box().run()`.
const MEMBER_PROOF_CONTROLS: &str = concat!(
    "class Box {\n",
    "  run() {}\n",
    "  go() { return this.run(); }\n",
    "}\n",
    "declare const b: Box;\n",
    "export const u = b.run();\n",
    "export const v = new Box().run();\n",
);

#[test]
fn the_member_proof_controls_all_stay_in_the_set() {
    let snapshot = snapshot_for(project(), URI, MEMBER_PROOF_CONTROLS);
    for caret in [0, 1, 2, 3] {
        assert_eq!(
            occurrences_of(
                MEMBER_PROOF_CONTROLS,
                "run",
                &rename_ranges(&snapshot, MEMBER_PROOF_CONTROLS, "run", caret)
            ),
            vec![0, 1, 2, 3],
            "caret #{caret} answers the declaration and every provable use (r551: offsets 14, 39, 96, 130)"
        );
    }
}

// ----------------------------------------------------- class expression pins

/// A class expression's member is the expression body's member.
///
/// Reference (r551, group `class_expr_member_use`): the member caret and the
/// `c.m()` caret both answer `[1:19, 3:3]` — the member declaration and its
/// use — while the outer const `C` answers its own declaration and `new C()`
/// (`[1:7, 2:15]`), never the member. The class *declaration* spelling answers
/// the identical sets (`class_decl_isolated`, `class_decl_member_use`), which
/// is the symmetry this pin locks.
const CLASS_EXPRESSION: &str = concat!(
    "const C = class { m() { return 1; } };\n",
    "const c = new C();\n",
    "c.m();\n",
);

#[test]
fn a_class_expression_member_is_a_member_of_the_expression_body() {
    let snapshot = snapshot_for(project(), URI, CLASS_EXPRESSION);
    // Occurrences of `m`: the member declaration, `c.m`.
    for occurrence in 0..2 {
        assert_eq!(
            occurrences_of(
                CLASS_EXPRESSION,
                "m",
                &rename_ranges(&snapshot, CLASS_EXPRESSION, "m", occurrence)
            ),
            vec![0, 1],
            "caret #{occurrence} answers the member and its use (r551: [1:19, 3:3])"
        );
        assert_eq!(
            definition_at(&snapshot, CLASS_EXPRESSION, "m", occurrence),
            Some(lsp_types::Location {
                uri: URI.parse().expect("valid URI"),
                range: range_of(CLASS_EXPRESSION, "m", 0),
            }),
            "caret #{occurrence} defines the member's declaration token"
        );
    }
    assert_eq!(
        occurrences_of(
            CLASS_EXPRESSION,
            "C",
            &rename_ranges(&snapshot, CLASS_EXPRESSION, "C", 0)
        ),
        vec![0, 1],
        "the outer const answers its declaration and `new C()` (r551: [1:7, 2:15])"
    );
    assert_eq!(
        rename_edits(&snapshot, CLASS_EXPRESSION, "m", 1, "run"),
        vec![
            (range_of(CLASS_EXPRESSION, "m", 0), "run".to_string()),
            (range_of(CLASS_EXPRESSION, "m", 1), "run".to_string()),
        ],
        "the member's edit set is exact"
    );
}

/// A class expression's member name that collides with an outer binding: the
/// outer rename rewrites its own declaration and the method body's reference,
/// the member caret answers the member token alone.
///
/// Reference (r551, group `class_expr_collision`): outer `m` -> `[1:10, 2:32]`,
/// member `m` -> `[2:19]`, the method body's `m` -> `[1:10, 2:32]`. The same
/// answers the earlier review measured for the class *declaration* spelling.
const CLASS_EXPRESSION_COLLISION: &str = concat!(
    "function m() {}\n",
    "const C = class { m() { return m; } };\n",
);

#[test]
fn a_class_expression_member_and_its_outer_collision_stay_separate() {
    let snapshot = snapshot_for(project(), URI, CLASS_EXPRESSION_COLLISION);
    // Occurrences: the outer function, the member declaration, the
    // method body's reference.
    assert_eq!(
        occurrences_of(
            CLASS_EXPRESSION_COLLISION,
            "m",
            &rename_ranges(&snapshot, CLASS_EXPRESSION_COLLISION, "m", 0)
        ),
        vec![0, 2],
        "the outer rename never takes the member name (r551: [1:10, 2:32])"
    );
    assert_eq!(
        occurrences_of(
            CLASS_EXPRESSION_COLLISION,
            "m",
            &rename_ranges(&snapshot, CLASS_EXPRESSION_COLLISION, "m", 2)
        ),
        vec![0, 2],
        "the body's reference is the outer binding's (r551: [1:10, 2:32])"
    );
    assert_eq!(
        occurrences_of(
            CLASS_EXPRESSION_COLLISION,
            "m",
            &rename_ranges(&snapshot, CLASS_EXPRESSION_COLLISION, "m", 1)
        ),
        vec![1],
        "the member caret answers the member token alone (r551: [2:19])"
    );
    assert_eq!(
        rename_edits(&snapshot, CLASS_EXPRESSION_COLLISION, "m", 1, "run"),
        vec![(
            range_of(CLASS_EXPRESSION_COLLISION, "m", 1),
            "run".to_string()
        )],
        "the member's edit set is the member token"
    );
}

/// A **string-key** member use (`b['run']`) is a member spelling: the
/// declaration's own rename rewrites the string's content, and a caret on that
/// content anchors the very same member — the caret must not answer nothing
/// while its own token is in the set.
///
/// REFERENCE (r551, probe `/tmp/hapx-probe-b/probe2.js`, group
/// `string_key_caret`, zero diagnostics): the member caret answers
/// `[2:3+3, 5:4+3]` — the declaration and the string's content at `5:4` — and a
/// caret on the string's content answers the same pair (`getRenameInfo` reports
/// `kind = method` with the trigger span on the content).
const STRING_KEY: &str = concat!(
    "class Box {\n",
    "  run() {}\n",
    "}\n",
    "const b = new Box();\n",
    "b['run']();\n",
);

#[test]
fn a_string_key_member_use_caret_answers_the_member() {
    let snapshot = snapshot_for(project(), URI, STRING_KEY);
    // Occurrences: the member declaration, the string's content.
    for caret in [0, 1] {
        assert_eq!(
            occurrences_of(
                STRING_KEY,
                "run",
                &rename_ranges(&snapshot, STRING_KEY, "run", caret)
            ),
            vec![0, 1],
            "caret #{caret} answers the member's declaration and the string key (r551: `[2:3, 5:4]`)"
        );
    }
    assert_eq!(
        prepare_rename(&snapshot, URI, position_of(STRING_KEY, "run", 1)),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(STRING_KEY, "run", 1),
            placeholder: "run".to_string(),
        }),
        "prepareRename offers the string's **content** — the range the edit replaces"
    );
}

/// A class-expression member's **cross-file** use: `export const C = class { m()
/// {} }` in one file, `import { C } from './lib'; new C().m()` in another. The
/// importer binds the declarator that holds the expression, so the page's use is
/// a use of the member and has to join its set — the same rule the class
/// *declaration* spelling has always had.
///
/// REFERENCE (r551, probe `/tmp/hapx-probe-b/probe2.js`, group
/// `class_expr_cross_file` with a `resolveModuleNames` hook so `./lib` resolves;
/// the control group `class_decl_cross_file_control` answers the identical
/// shape): caret on the member in `lib.ets` -> `[1:26+1, 2:44+1]` — the
/// declaration and the page's `new C().m()`. Identity: compilerVersion 4.9.5,
/// packageVersion 4.9.5-h1.AllScenario.devecostudio.r551, typescript.js sha256
/// 11a4f95e…b35de.
/// TASK `R0-CLASSEXPR-MEMBER-USE-CARET`: a caret **on the imported use**
/// (`new C().m()` in the page) answers the member, not nothing. The declaration
/// caret already reached the page's use (`f6a428d`); the use caret resolved the
/// receiver through the importing file's own scope only, so the imported
/// declarator holding the class expression resolved nowhere.
///
/// REFERENCE (r551, probe group `class_expr_cross_file`): the declaration caret
/// and the page's use caret both answer `[1:26+1, 2:44+1]` — the library's
/// declaration and the page's `new C().m()`, measured again on this fixture as
/// `{ce_lib 25, ce_page 55}`.
#[test]
fn a_cross_file_class_expression_member_use_caret_answers_the_member() {
    const LIB_TEXT: &str = "export const C = class { m() {} };\n";
    const PAGE_TEXT: &str =
        "import { C } from '../lib';\nexport const c = new C();\nexport const u = new C().m();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    let page_uri = project.open(PAGE_REL, PAGE_TEXT);
    project.host.preload_project();
    let snapshot = project.snapshot();
    let use_position = position_of(PAGE_TEXT, "m", 0);
    assert_eq!(
        prepare_rename(&snapshot, &page_uri, use_position),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(PAGE_TEXT, "m", 0),
            placeholder: "m".to_string(),
        }),
        "the use caret is offered with the page's own token as the placeholder"
    );
    let edit = rename(&snapshot, &page_uri, use_position, "go")
        .expect("valid new name")
        .expect("the use caret answers the member");
    let mut edits: Vec<(lsp_types::Uri, lsp_types::Range)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_iter()
        .flat_map(|(uri, edits)| edits.into_iter().map(move |edit| (uri.clone(), edit.range)))
        .collect();
    edits.sort_by_key(|(uri, range)| (uri.as_str().to_string(), range.start.line));
    assert_eq!(
        edits,
        vec![
            (
                lib_uri.parse().expect("valid URI"),
                range_of(LIB_TEXT, "m", 0)
            ),
            (
                path_to_uri(&project.path(PAGE_REL))
                    .parse()
                    .expect("valid URI"),
                range_of(PAGE_TEXT, "m", 0)
            ),
        ],
        "the declaration and the page's use, from the use caret (r551: `[1:26+1, 2:44+1]`)"
    );
}

#[test]
fn a_class_expression_members_cross_file_use_joins_the_set() {
    const LIB_TEXT: &str = "export const C = class { m() {} };\n";
    const PAGE_TEXT: &str =
        "import { C } from '../lib';\nexport const c = new C();\nexport const u = new C().m();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    project.open(PAGE_REL, PAGE_TEXT);
    let member = position_of(LIB_TEXT, "m", 0);
    let incomplete = project.snapshot();
    project.host.preload_project();
    let complete = project.snapshot();
    // The page is in the table, so the unproven table refuses the cross-document
    // edit rather than answering the declaring file alone.
    assert!(rename_requires_complete_project(
        &incomplete,
        &lib_uri,
        member
    ));
    assert!(prepare_rename(&incomplete, &lib_uri, member).is_none());
    let edit = rename(&complete, &lib_uri, member, "go")
        .expect("valid new name")
        .expect("the complete table answers the member");
    let mut edits: Vec<(lsp_types::Uri, lsp_types::Range)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_iter()
        .flat_map(|(uri, edits)| edits.into_iter().map(move |edit| (uri.clone(), edit.range)))
        .collect();
    edits.sort_by_key(|(uri, range)| (uri.as_str().to_string(), range.start.line));
    assert_eq!(
        edits,
        vec![
            (
                lib_uri.parse().expect("valid URI"),
                range_of(LIB_TEXT, "m", 0)
            ),
            (
                path_to_uri(&project.path(PAGE_REL))
                    .parse()
                    .expect("valid URI"),
                range_of(PAGE_TEXT, "m", 0)
            ),
        ],
        "the declaration and the page's use (r551: `1:26+1, 2:44+1`)"
    );
}

// ----------------------------------------------- nested / exported type bodies

/// A class nested in a namespace is a type body: its member is a member, not a
/// same-named module binding.
///
/// Reference (r551, group `namespace_nested_class_in_file`): the nested
/// `run() {}` answers `[3:5, 7:3]` — its declaration and `b.run()` with
/// `const b = new NS.Box()`. With a same-named module binding beside it
/// (group `nested_namespace_member_collision`) the reference separates the two
/// symbols: `const run` answers `[1:7, 9:18]`, the nested member `[4:5, 8:3]`.
/// Before this slice the nested class was invisible to the member walker
/// (`R0-MEMBER-NESTED-TYPEBODY`), so the caret answered the module binding and
/// the nested member's own declaration set was never the member's.
const NAMESPACE_NESTED: &str = concat!(
    "namespace NS {\n",
    "  export class Box {\n",
    "    run() {}\n",
    "  }\n",
    "}\n",
    "const b = new NS.Box();\n",
    "b.run();\n",
);

/// The same nested body with a same-named module-level `const` beside it.
const NAMESPACE_NESTED_COLLISION: &str = concat!(
    "const run = 1;\n",
    "namespace NS {\n",
    "  export class Box {\n",
    "    run() {}\n",
    "  }\n",
    "}\n",
    "const b = new NS.Box();\n",
    "b.run();\n",
    "export const u = run;\n",
);

#[test]
fn a_namespace_nested_class_member_is_a_member_of_its_own_body() {
    let snapshot = snapshot_for(project(), URI, NAMESPACE_NESTED);
    // Occurrences: the nested member's declaration, `b.run`.
    assert_eq!(
        occurrences_of(
            NAMESPACE_NESTED,
            "run",
            &rename_ranges(&snapshot, NAMESPACE_NESTED, "run", 0)
        ),
        vec![0, 1],
        "the nested member answers its declaration and its use (r551: [3:5, 7:3])"
    );
    assert_eq!(
        rename_edits(&snapshot, NAMESPACE_NESTED, "run", 1, "go"),
        vec![
            (range_of(NAMESPACE_NESTED, "run", 0), "go".to_string()),
            (range_of(NAMESPACE_NESTED, "run", 1), "go".to_string()),
        ],
        "the nested member's edit set is exact"
    );

    // The collision: the two symbols never merge, in either direction.
    let snapshot = snapshot_for(project(), URI, NAMESPACE_NESTED_COLLISION);
    // Occurrences: the module `const run`, the nested member's
    // declaration, `b.run`, the module use `run`.
    assert_eq!(
        occurrences_of(
            NAMESPACE_NESTED_COLLISION,
            "run",
            &rename_ranges(&snapshot, NAMESPACE_NESTED_COLLISION, "run", 0)
        ),
        vec![0, 3],
        "the module binding answers its own tokens (r551: [1:7, 9:18])"
    );
    for occurrence in [1, 2] {
        assert_eq!(
            occurrences_of(
                NAMESPACE_NESTED_COLLISION,
                "run",
                &rename_ranges(&snapshot, NAMESPACE_NESTED_COLLISION, "run", occurrence)
            ),
            vec![1, 2],
            "the nested member answers its declaration and `b.run()` (r551: [4:5, 8:3]) from caret #{occurrence}"
        );
    }
}

/// `R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE` (**P1, closed**): a member of an
/// **exported** type body is reachable from another file through the body's own
/// export path, so its rename needs the complete project file table — the export
/// edge [`rename_requires_complete_project`] already applies to declarations,
/// taken through the type body that owns the member. `Navigation`'s
/// `member_body_reachable_from_another_file` answers it: whether any export path
/// of the declaring module publishes that body — the body's own export row
/// (`export class Box`, `export { Box as Widget }`, `export default class Box`),
/// the declarator that holds it as a class expression
/// (`export const C = class { … }`), or an exported container above it
/// (`export namespace NS { class Box { … } }`, reachable through `NS`).
///
/// That condition is exactly the occurrence scan's precondition, not an
/// approximation of it: `member_uses_in_other_files` skips every file whose
/// `class_bindings` is empty, and a non-empty binding set needs an import that
/// resolves to this very body — so "another file can bind the body" and
/// "another file can contribute a stale spelling of the member" are one
/// question. Before the fix the predicate answered `false` for every member (a
/// member has no module-scope item, so
/// `declaration_reachable_from_another_file` returned `false` for it) and the
/// request answered a **partial** WorkspaceEdit: the declaring file was
/// rewritten while a closed importer kept the old spelling, which the reference
/// then reports as TS2339 on that importer.
///
/// Closing it tightened **35 behaviour pins** in `rename_closure_safety.rs` to
/// the exact refusal plus the complete table's exact edit set, and the shapes no
/// export path publishes (`class Box { run() {} }`) keep renaming in-file on an
/// unproven table, which that file's `LOCAL_SHAPES` matrix and the control below
/// pin.
///
/// The condition above is the **type-side** one: the body is what an importer
/// binds. A module exporting a **value** of the body's type
/// (`export const box = new Box()`, `export function make(): Box`) lets a closed
/// importer reach the member through that value without naming the body; that
/// route (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`) must fail closed in **every**
/// table state, and it is pinned shape by shape in
/// `tests/analysis/member_value_export_safety.rs` — out of this file's scope, but no
/// longer a hole.
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let model = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "member-scope-separation".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(model, Arc::new(SdkModel::empty())),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.temp.path().join(rel)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

const EXPORTED_LIB: &str = "export class Box {\n  run() {}\n}\n";
const EXPORTED_PAGE: &str = "import { Box } from '../lib';\nexport const u = new Box().run();\n";
const LIB_REL: &str = "entry/src/main/ets/lib.ets";
const PAGE_REL: &str = "entry/src/main/ets/pages/page.ets";

/// The pin `R0-MEMBER-EXPORTED-BODY-NEEDS-TABLE` covers this regression: `lib`
/// is open, `page` is on disk and closed, and the page holds the only use of the member. On the
/// unproven table the defect answered the declaring file's token alone — a
/// `WorkspaceEdit` that looks successful while the page keeps the old name.
/// Now the predicate refuses it, `prepareRename` agrees, and the preload answers
/// the exact two-document set.
#[test]
fn a_member_of_an_exported_type_body_needs_the_complete_table() {
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, EXPORTED_LIB);
    let page = project.write(PAGE_REL, EXPORTED_PAGE);
    let page_uri = path_to_uri(&page);
    let member = position_of(EXPORTED_LIB, "run", 0);
    let before = project.snapshot();
    assert!(!before.project_inputs_complete(), "nothing was preloaded");
    assert!(
        rename_requires_complete_project(&before, &lib_uri, member),
        "an exported type body's member is reachable from a file outside the table"
    );
    assert_eq!(
        prepare_rename(&before, &lib_uri, member),
        None,
        "prepareRename must refuse what rename refuses"
    );
    assert!(
        matches!(
            rename(&before, &lib_uri, member, "go"),
            Err(RenameError::IncompleteProject(_))
        ),
        "the unproven table must refuse, never answer the declaring file alone"
    );

    project.host.preload_project();
    let after = project.snapshot();
    assert!(
        after.project_inputs_complete(),
        "the preload publishes the complete table"
    );
    assert!(
        rename_requires_complete_project(&after, &lib_uri, member),
        "the shape needs the table whatever its state"
    );
    let edit = rename(&after, &lib_uri, member, "go")
        .expect("a complete table must not refuse")
        .expect("the member resolves");
    let mut keys: Vec<String> = edit
        .changes
        .as_ref()
        .expect("changes are keyed per document")
        .keys()
        .map(|uri| uri.as_str().to_string())
        .collect();
    keys.sort();
    let mut expected_keys = vec![lib_uri.clone(), page_uri.clone()];
    expected_keys.sort();
    assert_eq!(
        keys, expected_keys,
        "the complete table covers the closed importer too"
    );
    for (uri, source) in [(&lib_uri, EXPORTED_LIB), (&page_uri, EXPORTED_PAGE)] {
        let edits: Vec<lsp_types::TextEdit> = edit
            .changes
            .as_ref()
            .and_then(|changes| {
                changes
                    .iter()
                    .find(|(found, _)| found.as_str() == uri.as_str())
                    .map(|(_, edits)| edits.clone())
            })
            .expect("the document has edits");
        let start = position_of(source, "run", 0);
        assert_eq!(
            edits,
            vec![lsp_types::TextEdit {
                range: lsp_types::Range {
                    start,
                    end: lsp_types::Position {
                        line: start.line,
                        character: start.character + "run".len() as u32,
                    },
                },
                new_text: "go".to_string(),
            }],
            "exactly the member token in {uri}"
        );
    }

    // A **non-exported** type body stays in-file without the table: the
    // negative control that keeps the edge about export visibility rather than
    // about members in general.
    let mut local = Project::new();
    let local_uri = local.open(LIB_REL, "class Box {\n  run() {}\n}\n");
    let local_member = position_of("class Box {\n  run() {}\n}\n", "run", 0);
    let local_before = local.snapshot();
    assert!(!local_before.project_inputs_complete());
    assert!(
        !rename_requires_complete_project(&local_before, &local_uri, local_member),
        "a file-local type body's member cannot cross files"
    );
    assert!(prepare_rename(&local_before, &local_uri, local_member).is_some());
}

/// The nested-namespace page half: `new NS.Box()` is a provable receiver — the
/// imported namespace's own member is a type body this layer can resolve — so
/// the page's use joins the member's set.
///
/// REFERENCE (r551, probe `/tmp/hapx-probe-b/probe2.js`, group
/// `nested_namespace_class`): the nested `run() {}` answers `[3:5, 6:24]` —
/// its declaration and the page's `new NS.Box().run()`. Identity:
/// compilerVersion 4.9.5, packageVersion
/// 4.9.5-h1.AllScenario.devecostudio.r551, typesha256 11a4f95e…b35de.
#[test]
fn a_namespace_qualified_page_use_joins_the_members_set() {
    const LIB_TEXT: &str = "export namespace NS {\n  export class Box {\n    run() {}\n  }\n}\n";
    const PAGE_TEXT: &str = "import { NS } from '../lib';\nexport const u = new NS.Box().run();\n";
    let mut project = Project::new();
    let lib_uri = project.open(LIB_REL, LIB_TEXT);
    let page_uri = project.open(PAGE_REL, PAGE_TEXT);
    let member = position_of(LIB_TEXT, "run", 0);
    for preloaded in [false, true] {
        if preloaded {
            project.host.preload_project();
        }
        let snapshot = project.snapshot();
        let state = if preloaded { "preloaded" } else { "incomplete" };
        assert!(
            snapshot.is_open(&page_uri),
            "[{state}]: the page is in the file table"
        );
        if preloaded {
            let edit = rename(&snapshot, &lib_uri, member, "go")
                .expect("valid new name")
                .expect("the complete table answers the member");
            let edits: Vec<(lsp_types::Range, String)> = {
                let mut edits: Vec<(lsp_types::Range, String)> = edit
                    .changes
                    .expect("changes are keyed per document")
                    .into_values()
                    .flatten()
                    .map(|edit| (edit.range, edit.new_text))
                    .collect();
                edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
                edits
            };
            assert_eq!(
                edits,
                // Sorted by UTF-16 position across documents, the order the
                // assertion's own sort establishes.
                vec![
                    (range_of(PAGE_TEXT, "run", 0), "go".to_string()),
                    (range_of(LIB_TEXT, "run", 0), "go".to_string()),
                ],
                "[{state}]: the declaration and the qualified page use (r551: [3:5, 6:24])"
            );
        } else {
            // The page is in the table, so the incomplete state refuses rather
            // than answering the declaring file alone: the span edge is the
            // table's, and the message says so.
            let message = format!(
                "{:?}",
                rename(&snapshot, &lib_uri, member, "go")
                    .expect_err("the edit crosses documents on an unproven table")
            );
            assert!(
                message.contains("project file table is incomplete"),
                "[{state}]: the refusal is the table's: {message}"
            );
            assert_eq!(prepare_rename(&snapshot, &lib_uri, member), None);
        }
    }
}
