//! The pure references/rename rules over app resource identities.
//!
//! Everything here is a function of frozen inputs: an index built from an
//! in-memory resource tree and an occurrence table assembled by hand. No file
//! is read, no host is started. The cases are the ones the planner's refusal
//! rule is stated for:
//!
//! * success — one identity's qualifier variants and its static uses are one
//!   edit set, in stable order and with no overlap;
//! * boundary — include/exclude declarations, a same-name no-op, a dynamic
//!   call that cannot spell the identity, and the reference budget;
//! * failure — invalid name, media identity, undeclared identity, same-scope
//!   conflict, dynamic spell, unparsed/stale partial table, incomplete index,
//!   an unmappable name range and overlapping edits, each a complete refusal;
//! * agreement — `prepareRename` and `rename` decide the same thing, so the
//!   advertisement can never promise an edit the rename refuses.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::resources::{
    DynamicRisk, OccurrenceRole, OccurrenceTable, ReferenceOccurrence, RenameTarget,
    ResourceDependencies, ResourceId, ResourceInputs, ResourceKind, ResourceLimits,
    ResourceRenamePlan, ResourceRenameRefusal, ResourceRoot, ResourceScope, build_index,
    plan_resource_rename, prepare_resource_rename, resource_references, validate_resource_name,
};
use arkts_lsp::text::TextRange;

const RESOURCES: &str = "/p/entry/resources";
const BASE_ELEMENT: &str = "/p/entry/resources/base/element/string.json";
const DARK_ELEMENT: &str = "/p/entry/resources/dark/element/string.json";
const MEDIA: &str = "/p/entry/resources/base/media/icon.png";
const ETS_USE: &str = "/p/entry/src/main/ets/pages/Index.ets";
const CONFIG_USE: &str = "/p/entry/src/main/module.json5";

const BASE_TEXT: &str = "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Module\" },\n    { \"name\": \"other\", \"value\": \"Other\" }\n  ]\n}\n";
const DARK_TEXT: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Dark\" }\n  ]\n}\n";

fn range(start: u32, end: u32) -> TextRange {
    TextRange::new(start.into(), end.into())
}

fn entry() -> ResourceScope {
    ResourceScope::Module("entry".to_string())
}

fn title() -> ResourceId {
    ResourceId::new(ResourceKind::String, "title")
}

/// The byte range of the `name` value of `name` in `text`.
fn name_range(text: &str, name: &str) -> TextRange {
    let spelling = format!("\"{name}\"");
    let start = text.find(&spelling).expect("the declared name") + 1;
    range(start as u32, (start + name.len()) as u32)
}

fn index_of(
    texts: &[(&str, &str)],
    directories: &[&str],
    degraded: Vec<String>,
) -> arkts_lsp::resources::ResourceIndex {
    let mut files: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
    for (path, text) in texts {
        files.insert(PathBuf::from(path), Arc::from(*text));
    }
    let directories: BTreeSet<PathBuf> = directories.iter().map(PathBuf::from).collect();
    let inputs = ResourceInputs {
        roots: vec![ResourceRoot {
            dir: PathBuf::from(RESOURCES),
            scope: entry(),
        }],
        files,
        directories,
        degraded,
        sys: None,
    };
    build_index(&inputs, &ResourceLimits::default())
}

fn index(degraded: Vec<String>) -> arkts_lsp::resources::ResourceIndex {
    index_of(
        &[
            (BASE_ELEMENT, BASE_TEXT),
            (DARK_ELEMENT, DARK_TEXT),
            (MEDIA, ""),
        ],
        &["base", "base/element", "base/media", "dark", "dark/element"],
        degraded,
    )
}

fn limits(max_references: usize) -> ResourceLimits {
    ResourceLimits {
        max_references,
        ..ResourceLimits::default()
    }
}

fn use_occurrence(
    file: &str,
    role: OccurrenceRole,
    role_start: u32,
    name_range: Option<TextRange>,
) -> ReferenceOccurrence {
    ReferenceOccurrence {
        file: PathBuf::from(file),
        module: Some("entry".to_string()),
        id: title(),
        name_range,
        literal_range: range(role_start, role_start + 20),
        role,
    }
}

/// The one ETS and one config use of `app.string.title`, at stable offsets.
fn complete_table() -> OccurrenceTable {
    OccurrenceTable {
        references: vec![
            use_occurrence(ETS_USE, OccurrenceRole::EtsUse, 10, Some(range(20, 25))),
            use_occurrence(
                CONFIG_USE,
                OccurrenceRole::ConfigUse,
                40,
                Some(range(50, 55)),
            ),
            // A different identity spelled in the same files is not this one's.
            ReferenceOccurrence {
                id: ResourceId::new(ResourceKind::String, "other"),
                ..use_occurrence(ETS_USE, OccurrenceRole::EtsUse, 60, Some(range(70, 75)))
            },
        ],
        dynamic: Vec::new(),
        unparsed: Vec::new(),
        stale: Vec::new(),
        table_complete: true,
    }
}

fn target_from_use() -> RenameTarget {
    RenameTarget {
        id: title(),
        owner: None,
        caret_module: Some("entry".to_string()),
    }
}

fn target_from_declaration() -> RenameTarget {
    RenameTarget {
        id: title(),
        owner: Some(entry()),
        caret_module: Some("entry".to_string()),
    }
}

fn plan(
    index: &arkts_lsp::resources::ResourceIndex,
    limits: &ResourceLimits,
    target: &RenameTarget,
    table: &OccurrenceTable,
    new_name: &str,
) -> Result<Option<ResourceRenamePlan>, ResourceRenameRefusal> {
    plan_resource_rename(
        index,
        &ResourceDependencies::default(),
        limits,
        target,
        new_name,
        table,
    )
}

// ------------------------------------------------------------------- success

#[test]
fn references_list_every_variant_and_every_static_use() {
    let index = index(Vec::new());
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        true,
    );
    assert_eq!(outcome.owner, Some(entry()));
    assert!(outcome.is_complete, "degraded: {:?}", outcome.degraded);
    assert!(outcome.degraded.is_empty());
    assert_eq!(
        outcome
            .locations
            .iter()
            .map(|location| (location.file.as_path(), location.range, location.role))
            .collect::<Vec<_>>(),
        vec![
            (
                Path::new(BASE_ELEMENT),
                name_range(BASE_TEXT, "title"),
                OccurrenceRole::Declaration
            ),
            (
                Path::new(DARK_ELEMENT),
                name_range(DARK_TEXT, "title"),
                OccurrenceRole::Declaration
            ),
            (Path::new(ETS_USE), range(20, 25), OccurrenceRole::EtsUse),
            (
                Path::new(CONFIG_USE),
                range(50, 55),
                OccurrenceRole::ConfigUse
            ),
        ],
        "both qualifier variants, then the uses by file and position"
    );
    assert_eq!(
        outcome.locations[0].variant, None,
        "the base variant is labelled base"
    );
    assert_eq!(
        outcome.locations[1].variant.as_deref(),
        Some("dark"),
        "a qualifier variant keeps its qualifier"
    );
    assert_eq!(
        outcome.locations[0].module.as_deref(),
        Some("entry"),
        "the owning module travels with the declaration"
    );
}

#[test]
fn references_without_the_declaration_half_list_only_uses() {
    let index = index(Vec::new());
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        false,
    );
    assert_eq!(
        outcome
            .locations
            .iter()
            .map(|location| location.role)
            .collect::<Vec<_>>(),
        vec![OccurrenceRole::EtsUse, OccurrenceRole::ConfigUse]
    );
}

#[test]
fn a_rename_plan_rewrites_the_variants_and_the_uses_without_overlap() {
    let index = index(Vec::new());
    let plan = plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        "renamed",
    )
    .expect("the plan is answerable")
    .expect("the identity resolves");
    assert_eq!(plan.id, title());
    assert_eq!(plan.owner, entry());
    assert_eq!(plan.edits.len(), 4);
    assert_eq!(plan.declarations().count(), 2);
    assert_eq!(plan.uses().count(), 2);
    for pair in plan.edits.windows(2) {
        assert!(
            pair[0].file < pair[1].file
                || (pair[0].file == pair[1].file && pair[0].range.end() <= pair[1].range.start()),
            "edits are sorted and non-overlapping: {:?}",
            plan.edits
        );
    }
    assert_eq!(
        plan.edits
            .iter()
            .map(|edit| (edit.file.clone(), edit.range, edit.role))
            .collect::<Vec<_>>(),
        vec![
            (
                PathBuf::from(BASE_ELEMENT),
                name_range(BASE_TEXT, "title"),
                OccurrenceRole::Declaration
            ),
            (
                PathBuf::from(DARK_ELEMENT),
                name_range(DARK_TEXT, "title"),
                OccurrenceRole::Declaration
            ),
            (
                PathBuf::from(ETS_USE),
                range(20, 25),
                OccurrenceRole::EtsUse
            ),
            (
                PathBuf::from(CONFIG_USE),
                range(50, 55),
                OccurrenceRole::ConfigUse
            ),
        ],
        "every variant's name and every use's name segment, sorted by file"
    );
}

#[test]
fn a_declaration_caret_owns_its_scope_without_resolving_it() {
    let index = index(Vec::new());
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_declaration(),
        &complete_table(),
        true,
    );
    assert_eq!(outcome.owner, Some(entry()));
    assert_eq!(outcome.locations.len(), 4);
}

// ------------------------------------------------------------------ boundary

#[test]
fn a_rename_to_the_same_name_is_an_empty_but_gated_plan() {
    let index = index(Vec::new());
    let plan = plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        "title",
    )
    .expect("a no-op still passes the completeness gate")
    .expect("the identity resolves");
    assert!(plan.edits.is_empty(), "nothing to rewrite");
}

#[test]
fn a_dynamic_call_that_cannot_spell_the_identity_is_not_a_risk() {
    let mut table = complete_table();
    table.dynamic.push(DynamicRisk {
        file: PathBuf::from(ETS_USE),
        range: range(80, 100),
        static_prefix: "sys.string.".to_string(),
    });
    let index = index(Vec::new());
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &table,
        true,
    );
    assert!(outcome.is_complete, "degraded: {:?}", outcome.degraded);
    plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &table,
        "renamed",
    )
    .expect("a prefix that cannot spell the identity does not refuse");
}

#[test]
fn the_reference_budget_bounds_the_answer_and_refuses_the_rename() {
    let index = index(Vec::new());
    let bounded = limits(1);
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &bounded,
        &target_from_use(),
        &complete_table(),
        true,
    );
    assert_eq!(outcome.locations.len(), 1, "the list is truncated");
    assert!(!outcome.is_complete, "a truncated list says so");
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("budget")),
        "degraded: {:?}",
        outcome.degraded
    );
    assert_eq!(
        plan(
            &index,
            &bounded,
            &target_from_use(),
            &complete_table(),
            "renamed"
        ),
        Err(ResourceRenameRefusal::BudgetTruncated {
            found: 2,
            budget: 1
        }),
        "a truncated rename is a refusal, not a partial edit"
    );
}

#[test]
fn an_undeclared_identity_has_no_locations_and_nothing_to_rename() {
    let index = index(Vec::new());
    let missing = RenameTarget {
        id: ResourceId::new(ResourceKind::String, "absent"),
        owner: None,
        caret_module: Some("entry".to_string()),
    };
    let table = OccurrenceTable {
        table_complete: true,
        ..OccurrenceTable::default()
    };
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &missing,
        &table,
        true,
    );
    assert_eq!(outcome.owner, None);
    assert!(outcome.locations.is_empty());
    assert!(
        outcome.is_complete,
        "nothing declares it over a complete table is the whole truth"
    );
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &missing,
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::Undeclared),
        "an unresolved spelling is a refusal, not a silent no-op"
    );
    assert_eq!(
        prepare_resource_rename(
            &index,
            &ResourceDependencies::default(),
            &ResourceLimits::default(),
            &missing,
            &table
        ),
        Err(ResourceRenameRefusal::Undeclared),
        "prepare and rename refuse the same identity"
    );
}

/// A same-scope duplicate (the same identity declared twice in one variant)
/// is one identity: references list both declarations and rename rewrites both
/// name segments.
#[test]
fn duplicate_declarations_are_one_identity_with_two_edits() {
    let text = "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"A\" },\n    { \"name\": \"title\", \"value\": \"B\" }\n  ]\n}\n";
    let mut files: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
    files.insert(PathBuf::from(BASE_ELEMENT), Arc::from(text));
    let directories: BTreeSet<PathBuf> = ["base", "base/element"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let index = build_index(
        &ResourceInputs {
            roots: vec![ResourceRoot {
                dir: PathBuf::from(RESOURCES),
                scope: entry(),
            }],
            files,
            directories,
            degraded: Vec::new(),
            sys: None,
        },
        &ResourceLimits::default(),
    );
    assert_eq!(
        index.duplicate_declarations().len(),
        1,
        "the second spelling is the duplicate the index records"
    );
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        true,
    );
    assert_eq!(
        outcome
            .locations
            .iter()
            .filter(|location| location.role == OccurrenceRole::Declaration)
            .count(),
        2,
        "both declarations of the one identity: {:?}",
        outcome.locations
    );
    let plan = plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        "renamed",
    )
    .expect("the identity resolves")
    .expect("the plan is answerable");
    assert_eq!(
        plan.declarations().count(),
        2,
        "each declaration's name segment is rewritten"
    );
    let mut ranges: Vec<TextRange> = plan.declarations().map(|edit| edit.range).collect();
    ranges.sort_by_key(|range| range.start());
    assert!(ranges[0].end() < ranges[1].start(), "{ranges:?}");
}

/// A qualifier directory that sorts before `base` (`ar/`) does not move ahead
/// of the base declaration in a references answer: declarations keep the
/// index's `base`-first variant order, and only the uses are sorted by position.
#[test]
fn a_qualifier_that_sorts_before_base_stays_after_it() {
    let ar_element = "/p/entry/resources/ar/element/string.json";
    let ar_text = "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"AR\" }\n  ]\n}\n";
    let index = index_of(
        &[(BASE_ELEMENT, BASE_TEXT), (ar_element, ar_text)],
        &["base", "base/element", "ar", "ar/element"],
        Vec::new(),
    );
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        true,
    );
    let declarations: Vec<&Path> = outcome
        .locations
        .iter()
        .filter(|location| location.role == OccurrenceRole::Declaration)
        .map(|location| location.file.as_path())
        .collect();
    assert_eq!(
        declarations,
        vec![Path::new(BASE_ELEMENT), Path::new(ar_element)],
        "base first, then the qualifier"
    );
}

/// A dynamic call whose static prefix is empty can spell any identity: the
/// references answer degrades and the rename refuses, never a partial plan.
#[test]
fn a_fully_opaque_dynamic_prefix_degrades_references_and_refuses_the_rename() {
    let mut table = complete_table();
    table.dynamic.push(DynamicRisk {
        file: PathBuf::from(ETS_USE),
        range: range(80, 100),
        static_prefix: String::new(),
    });
    let index = index(Vec::new());
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &table,
        true,
    );
    assert!(!outcome.is_complete);
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("dynamic $r call")),
        "degraded: {:?}",
        outcome.degraded
    );
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::DynamicReference {
            file: PathBuf::from(ETS_USE),
            range: range(80, 100),
        })
    );
}

// ------------------------------------------------------------------- failure

#[test]
fn an_invalid_resource_name_is_refused() {
    assert!(validate_resource_name("").is_err());
    assert!(validate_resource_name("1name").is_err());
    assert!(validate_resource_name("has space").is_err());
    assert!(validate_resource_name("has.dot").is_err());
    assert!(validate_resource_name("ok_name9").is_ok());
    assert!(validate_resource_name("_leading").is_ok());
    let index = index(Vec::new());
    let refusal = plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        "1bad",
    )
    .expect_err("an invalid name is refused");
    assert_eq!(refusal.token(), "invalid-name");
    assert_eq!(
        refusal.message(&title(), "1bad"),
        "cannot rename 'app.string.title' to '1bad': '1bad' is not a valid resource name (letters, digits and underscores, not starting with a digit)"
    );
}

#[test]
fn a_media_identity_is_refused_because_its_name_is_a_file_name() {
    let index = index(Vec::new());
    let media = RenameTarget {
        id: ResourceId::new(ResourceKind::Media, "icon"),
        owner: Some(entry()),
        caret_module: Some("entry".to_string()),
    };
    let table = OccurrenceTable {
        table_complete: true,
        ..OccurrenceTable::default()
    };
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &media,
            &table,
            "other_icon"
        ),
        Err(ResourceRenameRefusal::UnsupportedKind(ResourceKind::Media))
    );
    assert_eq!(
        prepare_resource_rename(
            &index,
            &ResourceDependencies::default(),
            &ResourceLimits::default(),
            &media,
            &table
        ),
        Err(ResourceRenameRefusal::UnsupportedKind(ResourceKind::Media))
    );
}

#[test]
fn a_same_scope_conflict_refuses_the_edit_that_would_merge_two_identities() {
    let index = index(Vec::new());
    let refusal = plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        "other",
    )
    .expect_err("the same scope already declares the target name");
    assert_eq!(
        refusal,
        ResourceRenameRefusal::Conflict {
            file: PathBuf::from(BASE_ELEMENT),
            range: name_range(BASE_TEXT, "other"),
        }
    );
    assert_eq!(refusal.token(), "conflict");
    assert!(
        refusal
            .message(&title(), "other")
            .contains("would merge two identities"),
        "{}",
        refusal.message(&title(), "other")
    );
}

#[test]
fn a_dynamic_call_that_could_spell_the_identity_refuses_the_rename() {
    let mut table = complete_table();
    table.dynamic.push(DynamicRisk {
        file: PathBuf::from(ETS_USE),
        range: range(80, 100),
        static_prefix: "app.string.".to_string(),
    });
    let index = index(Vec::new());
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::DynamicReference {
            file: PathBuf::from(ETS_USE),
            range: range(80, 100),
        })
    );
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &table,
        true,
    );
    assert!(
        !outcome.is_complete,
        "references report the same short table honestly"
    );
    assert!(
        outcome
            .degraded
            .iter()
            .any(|reason| reason.contains("dynamic $r call")),
        "degraded: {:?}",
        outcome.degraded
    );
}

#[test]
fn a_partial_table_refuses_the_rename_with_its_own_reason() {
    let index = index(Vec::new());
    let mut table = complete_table();
    table.table_complete = false;
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::IncompleteTable)
    );

    let mut table = complete_table();
    table.unparsed.push(PathBuf::from(ETS_USE));
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::UnparsedDocuments(vec![
            PathBuf::from(ETS_USE)
        ]))
    );

    let mut table = complete_table();
    table.stale.push(PathBuf::from(DARK_ELEMENT));
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::StaleIndex(vec![PathBuf::from(
            DARK_ELEMENT
        )]))
    );
}

#[test]
fn an_incomplete_index_refuses_the_rename() {
    let index = index(vec!["the product plan could not be proved".to_string()]);
    assert!(!index.completeness().is_complete());
    let refusal = plan(
        &index,
        &ResourceLimits::default(),
        &target_from_use(),
        &complete_table(),
        "renamed",
    )
    .expect_err("a short index cannot prove the declaration set");
    assert_eq!(refusal.token(), "incomplete-index");
    assert!(
        refusal
            .message(&title(), "renamed")
            .contains("the product plan could not be proved"),
        "{}",
        refusal.message(&title(), "renamed")
    );
}

#[test]
fn an_unmappable_use_range_is_listed_but_refuses_the_rename() {
    let index = index(Vec::new());
    let mut table = complete_table();
    table.references[0].name_range = None;
    let outcome = resource_references(
        &index,
        &ResourceDependencies::default(),
        &ResourceLimits::default(),
        &target_from_use(),
        &table,
        true,
    );
    assert!(
        outcome
            .locations
            .iter()
            .any(|location| location.file == Path::new(ETS_USE) && location.range == range(10, 30)),
        "references fall back to the literal: {:?}",
        outcome.locations
    );
    assert!(!outcome.is_complete);
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::UnmappableEdit {
            file: PathBuf::from(ETS_USE),
            range: range(10, 30),
        })
    );
}

#[test]
fn overlapping_edits_are_refused_rather_than_written() {
    let index = index(Vec::new());
    let mut table = complete_table();
    // A use whose name range sits inside the base declaration's name range:
    // the plan invariant is violated, so the plan is refused.
    let declaration = name_range(BASE_TEXT, "title");
    table.references.push(ReferenceOccurrence {
        file: PathBuf::from(BASE_ELEMENT),
        module: Some("entry".to_string()),
        id: title(),
        name_range: Some(range(
            u32::from(declaration.start()) + 1,
            u32::from(declaration.start()) + 3,
        )),
        literal_range: declaration,
        role: OccurrenceRole::ConfigUse,
    });
    assert_eq!(
        plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            "renamed"
        ),
        Err(ResourceRenameRefusal::OverlappingEdits(PathBuf::from(
            BASE_ELEMENT
        )))
    );
}

// ----------------------------------------------------------------- agreement

#[test]
fn prepare_and_rename_decide_the_same_complete_or_refused_set() {
    let index = index(Vec::new());
    let cases: Vec<(&str, OccurrenceTable)> = vec![
        ("renamed", complete_table()),
        {
            let mut table = complete_table();
            table.table_complete = false;
            ("renamed", table)
        },
        {
            let mut table = complete_table();
            table.stale.push(PathBuf::from(BASE_ELEMENT));
            ("renamed", table)
        },
        {
            let mut table = complete_table();
            table.references[1].name_range = None;
            ("renamed", table)
        },
    ];
    for (new_name, table) in cases {
        let prepared = prepare_resource_rename(
            &index,
            &ResourceDependencies::default(),
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
        );
        let planned = plan(
            &index,
            &ResourceLimits::default(),
            &target_from_use(),
            &table,
            new_name,
        );
        match (&prepared, &planned) {
            (Ok(Some(_)), Ok(Some(_))) => {}
            (Err(prepared), Err(planned)) => assert_eq!(prepared, planned),
            (prepared, planned) => panic!("prepare {prepared:?} and rename {planned:?} disagree"),
        }
    }
}
