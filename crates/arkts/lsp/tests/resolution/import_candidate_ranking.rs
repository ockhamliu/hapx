//! Auto-import candidate ranking: the cap applies to the **final** order.
//!
//! The candidate pass used to stop as soon as it had seen `cap` admissible
//! exports — in the catalog's own traversal order — and only then rank, dedup
//! and collapse them. In a project with more than `cap` matching names that
//! drops a late exact match or a module the caret file already imports, both of
//! which rank above the fuzzy candidates that displaced them. It also reported
//! an answer incomplete whenever the traversal (not the final list) passed the
//! cap, so a public barrel plus the declaration it re-exports counted twice.
//!
//! These tests pin the corrected contract:
//!
//! * a late exact match and a late [`ImportTier::Direct`] module survive the
//!   cap and rank first;
//! * the cap applies after the cross-public-tier collapse, so exactly `cap`
//!   final candidates is `complete` and only a real `(cap + 1)`-th is not;
//! * `sortText` is a fixed-width, forward tier rank: a client that re-sorts by
//!   it reproduces the server's Direct → SameDirectory → Project → Package →
//!   SdkKit → SdkOhos order, and repeated queries answer byte-identically with
//!   no provider read.
//!
//! Every fixture is a hermetic temporary project built from the shared
//! [`SdkFixture`]; the SDK half is the fixture's own in-memory declaration and
//! kit, never a real SDK installation.

use std::collections::HashSet;
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::{
    CandidateOutcome, CandidateQuery, CoverageGap, FormFilter, ImportCandidate, ImportTier,
    select_candidates,
};
use arkts_lsp::features::completion::completion;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, position_at};
use arkts_lsp_test_support::sdk_fixture::{Materialized, PAGE_REL, SdkFixture};
use lsp_types::CompletionItem;

// ------------------------------------------------------------------ fixture

/// A materialized temporary project + SDK, with the page open and the import
/// surface published exactly as the dispatch gate leaves it.
struct Project {
    /// Owns the fixture's temporary tree (RAII): dropping the project removes
    /// it. Never read; it exists to keep the directory alive.
    _materialized: Materialized,
    /// The page's URI, the key the snapshot stores it under.
    uri: String,
    host: AnalysisHost,
}

/// Build the fixture project with `source` as its page.
fn project(source: &str, fixture: SdkFixture) -> Project {
    let materialized = fixture
        .project_file(PAGE_REL, source)
        .materialize()
        .expect("the fixture materializes");
    let io = materialized.mem_io();
    let model = Arc::new(
        ProjectModel::discover_with_error(materialized.project_root())
            .expect("the fixture project discovers"),
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        materialized.sdk_root().to_path_buf(),
    ));
    let page = materialized.page_path();
    let uri = path_to_uri(&page);
    let mut host = AnalysisHost::with_loader_io(model, sdk, io);
    host.preload_project();
    host.open(Document::from_path(uri.clone(), &page, 1, source));
    host.prepare_import_surface(&page);
    Project {
        _materialized: materialized,
        uri,
        host,
    }
}

/// The shared candidate query the cap tests run: every form, no namespace
/// filter, nothing excluded and no target restriction.
fn select(project: &Project, prefix: &str, cap: usize) -> CandidateOutcome<ImportCandidate> {
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let catalog = snapshot.import_catalog();
    let from = graph.load_uri(&project.uri).expect("the page loads");
    let exclude = HashSet::new();
    let query = CandidateQuery {
        prefix,
        namespace: None,
        exclude: &exclude,
        targets: None,
        forms: FormFilter::Any,
        cap,
        visibility: None,
    };
    select_candidates(&catalog, &graph, &from, &query)
}

/// The local names of a candidate list, in the order it returns them.
fn names(outcome: &CandidateOutcome<ImportCandidate>) -> Vec<&str> {
    outcome
        .items
        .iter()
        .map(|candidate| candidate.local_name.as_str())
        .collect()
}

/// The import items of a completion answer: the ones carrying an import edit.
fn import_items(items: &[CompletionItem]) -> Vec<CompletionItem> {
    items
        .iter()
        .filter(|item| item.additional_text_edits.is_some())
        .cloned()
        .collect()
}

/// The verified specifier an import item's envelope names.
fn item_specifier(item: &CompletionItem) -> String {
    match item.data.as_ref().and_then(|data| data.get("specifier")) {
        Some(serde_json::Value::String(specifier)) => specifier.clone(),
        other => panic!("the item carries no specifier: {other:?}"),
    }
}

/// The `sortText` an import item carries.
fn item_sort_text(item: &CompletionItem) -> String {
    item.sort_text
        .clone()
        .unwrap_or_else(|| panic!("{item:?} carries no sortText"))
}

// ------------------------------------------------------------- cap ranking

/// A prefix match that the catalog presents **last** is still ranked first: the
/// cap takes the top of the sorted set, not the head of the traversal.
#[test]
fn a_late_exact_match_survives_the_cap_and_outranks_earlier_fuzzy_matches() {
    // `a` and `b` sort before `c` in the catalog (identity = file path), and
    // their exports only match `cap` as a substring while `c`'s is a prefix.
    let fixture = SdkFixture::new()
        .project_file(
            "entry/src/main/ets/pages/a.ets",
            "export const xcapOne = 1;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/b.ets",
            "export const xcapTwo = 2;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/c.ets",
            "export const capExact = 3;\n",
        );
    let project = project("const probe = cap;\n", fixture);

    let outcome = select(&project, "cap", 2);
    assert_eq!(
        names(&outcome),
        ["capExact", "xcapOne"],
        "the late prefix match ranks first; only the worse fuzzy match is dropped"
    );
    assert!(
        !outcome.complete,
        "the dropped second fuzzy match is a real (K+1)-th final candidate"
    );
    assert!(outcome.gaps.contains(&CoverageGap::ResultCapReached));
}

/// A module the caret file imports **late in catalog order** outranks the
/// same-directory fuzzy candidates and survives the cap.
#[test]
fn a_late_direct_module_survives_the_cap_and_ranks_first() {
    let fixture = SdkFixture::new()
        .project_file(
            "entry/src/main/ets/pages/a.ets",
            "export const xcapOne = 1;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/b.ets",
            "export const xcapTwo = 2;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/zz_direct.ets",
            "export const anchor = 0;\nexport const capDirect = 1;\n",
        );
    let project = project(
        "import { anchor } from './zz_direct';\nconst probe = cap;\n",
        fixture,
    );

    let outcome = select(&project, "cap", 2);
    assert_eq!(names(&outcome), ["capDirect", "xcapOne"]);
    assert_eq!(
        outcome.items[0].tier,
        ImportTier::Direct,
        "a module the file already imports is the Direct tier"
    );
    assert_eq!(outcome.items[0].specifier, "./zz_direct");
    assert!(!outcome.complete);
}

/// The Direct preference ranks a module but is **not** a publicness: a barrel
/// the file already imports and the same-directory file it re-exports are both
/// project modules, so both offers survive — the collapse is for the kit/ohos
/// and package/internal pairs, not for the requesting file's own preference.
#[test]
fn the_direct_preference_does_not_collapse_a_same_publicness_duplicate() {
    let fixture = SdkFixture::new()
        .project_file(
            "entry/src/main/ets/pages/bar.ets",
            "export { capTwin } from './helpers';\n",
        )
        .project_file(
            "entry/src/main/ets/pages/helpers.ets",
            "export const capTwin = 1;\n",
        );
    let project = project(
        "import { anchor } from './bar';\nconst probe = cap;\n",
        fixture,
    );

    let outcome = select(&project, "cap", 4);
    assert_eq!(
        names(&outcome),
        ["capTwin", "capTwin"],
        "one declaration reached through two project modules is two offers"
    );
    let tiers: Vec<ImportTier> = outcome
        .items
        .iter()
        .map(|candidate| candidate.tier)
        .collect();
    assert_eq!(tiers, [ImportTier::Direct, ImportTier::SameDirectory]);
    let specifiers: Vec<&str> = outcome
        .items
        .iter()
        .map(|candidate| candidate.specifier.as_str())
        .collect();
    assert_eq!(specifiers, ["./bar", "./helpers"]);
    assert!(
        outcome.complete,
        "two candidates under a cap of four is whole"
    );
}

/// The cap counts **collapsed** candidates: a kit barrel and the `@ohos.*`
/// declaration it re-exports are one final candidate, so a cap of one is the
/// whole answer and stays complete.
#[test]
fn the_cap_applies_after_the_collapse_so_exactly_k_is_complete() {
    let fixture = SdkFixture::new()
        .declaration("@ohos.twin", "export declare const capTwin: number;\n")
        .kit(
            "@kit.TwinKit",
            "import { capTwin } from '@ohos.twin';\nexport { capTwin };\n",
        );
    let project = project("const probe = cap;\n", fixture);

    let collapsed = select(&project, "cap", 1);
    assert_eq!(names(&collapsed), ["capTwin"]);
    assert_eq!(
        collapsed.items[0].specifier, "@kit.TwinKit",
        "the public barrel is the surviving representative"
    );
    assert!(
        collapsed.complete,
        "one collapsed candidate is exactly the cap, not a truncation"
    );
    assert!(
        !collapsed.gaps.contains(&CoverageGap::ResultCapReached),
        "no candidate was dropped, so the cap gap must not be reported"
    );
}

/// Exactly the cap is complete; a real `(cap + 1)`-th final candidate is what
/// makes the answer incomplete.
#[test]
fn exactly_the_cap_is_complete_and_one_more_final_candidate_is_incomplete() {
    let fixture = SdkFixture::new()
        .declaration(
            "@ohos.twin",
            "export declare const capTwin: number;\nexport declare const capOther: number;\n",
        )
        .kit(
            "@kit.TwinKit",
            "import { capTwin } from '@ohos.twin';\nexport { capTwin };\n",
        );
    let project = project("const probe = cap;\n", fixture);

    let at_cap = select(&project, "cap", 2);
    assert_eq!(
        names(&at_cap),
        ["capTwin", "capOther"],
        "the barrel's name plus the declaration's other name are the two final candidates"
    );
    assert!(at_cap.complete, "two final candidates are exactly the cap");

    let past_cap = select(&project, "cap", 1);
    assert_eq!(names(&past_cap), ["capTwin"]);
    assert!(
        !past_cap.complete,
        "the second final candidate is a real loss, so the answer is incomplete"
    );
    assert!(past_cap.gaps.contains(&CoverageGap::ResultCapReached));
}

// --------------------------------------------------------------- sortText

/// The six-tier project: one export per tier, all matching the typed `rank`.
fn rank_fixture() -> SdkFixture {
    SdkFixture::new()
        .project_file(
            "entry/oh-package.json5",
            r#"{ name: "entry", dependencies: { rankpkg: "1.0.0" } }"#,
        )
        .declaration("@ohos.rank", "export declare const rankOhos: number;\n")
        .kit("@kit.RankKit", "export declare const rankKit: number;\n")
        .project_file(
            "entry/oh_modules/rankpkg/index.ets",
            "export const rankPackage = 1;\n",
        )
        .project_file(
            "entry/src/main/ets/other/project.ets",
            "export const rankProject = 1;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/samedir.ets",
            "export const rankSame = 1;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/zz_direct.ets",
            "export const anchor = 0;\nexport const rankDirect = 1;\n",
        )
}

/// The page of [`rank_fixture`]: it already imports the Direct module, so its
/// export ranks at [`ImportTier::Direct`].
const RANK_PAGE: &str = "import { anchor } from './zz_direct';\nconst probe = rank;\n";

/// The specifiers of the six tiers, in the order the server ranks them.
const TIER_SPECIFIERS: [&str; 6] = [
    "./zz_direct",
    "./samedir",
    "../other/project",
    "rankpkg",
    "@kit.RankKit",
    "@ohos.rank",
];

/// A client that ignores the server's order and sorts by `sortText`
/// lexicographically still sees Direct → SameDirectory → Project → Package →
/// SdkKit → SdkOhos.
#[test]
fn a_client_re_sorting_by_sort_text_reproduces_the_tier_order() {
    let project = project(RANK_PAGE, rank_fixture());
    let snapshot = project.host.snapshot();
    let at = position_at(RANK_PAGE, offset_of(RANK_PAGE, "rank", 0) + 4);
    let imports = import_items(&completion(&snapshot, &project.uri, at));

    // `sortText` is compared ascending and lexicographically; the fixed-width,
    // forward tier rank is what makes the client's order agree. The rank used
    // to be `u8::MAX - tier`, which a client sort turns into SdkOhos … Direct.
    let mut client: Vec<(String, String)> = imports
        .iter()
        .map(|item| (item_sort_text(item), item_specifier(item)))
        .collect();
    client.sort_by(|left, right| left.0.cmp(&right.0));
    let client_order: Vec<String> = client.into_iter().map(|(_, specifier)| specifier).collect();
    assert_eq!(
        client_order, TIER_SPECIFIERS,
        "a client re-sorting by sortText sees the tier order, not its reverse"
    );

    let server_order: Vec<String> = imports.iter().map(item_specifier).collect();
    assert_eq!(
        server_order, TIER_SPECIFIERS,
        "the server returns the tiers in the same rank order"
    );
}

/// One revision answers one byte string, and a completion query reads no
/// provider input.
#[test]
fn repeated_ranking_queries_are_byte_stable_and_read_nothing() {
    let project = project(RANK_PAGE, rank_fixture());
    let snapshot = project.host.snapshot();
    let at = position_at(RANK_PAGE, offset_of(RANK_PAGE, "rank", 0) + 4);
    let reads = snapshot.provider_reads();

    let first = completion(&snapshot, &project.uri, at);
    let second = completion(&snapshot, &project.uri, at);
    assert!(!first.is_empty());
    assert_eq!(
        serde_json::to_string(&first).expect("items serialize"),
        serde_json::to_string(&second).expect("items serialize"),
        "the same revision answers byte-identically"
    );
    assert_eq!(
        snapshot.provider_reads(),
        reads,
        "a completion query performs no provider read"
    );
}

#[test]
fn pruning_matches_the_uncapped_order_for_every_cap_and_match_tier() {
    let mut fixture = SdkFixture::new();
    for index in 0..48 {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/pages/module{index:02}.ets"),
            format!(
                "export const {} = {index};\n",
                match index % 3 {
                    0 => format!("capName{index:02}"),
                    1 => format!("xcapName{index:02}"),
                    _ => format!("c_a_pName{index:02}"),
                }
            ),
        );
    }
    let project = project("const probe = cap;\n", fixture);
    let all = select(&project, "cap", usize::MAX);
    for cap in [0, 1, 2, 8, 16, 47, 48, 49] {
        let bounded = select(&project, "cap", cap);
        assert_eq!(
            names(&bounded),
            names(&all).into_iter().take(cap).collect::<Vec<_>>()
        );
        assert_eq!(bounded.complete, cap >= all.items.len());
    }
}

#[test]
fn request_local_resolution_settings_follow_the_next_snapshot() {
    use arkts_lsp::base_db::InputTransaction;
    let source = "const probe = cap;\n";
    let mut project = project(
        source,
        SdkFixture::new().project_file(
            "entry/src/main/ets/pages/Helper.ets",
            "export const capHelper = 1;\n",
        ),
    );
    let lower = project
        ._materialized
        .page_path()
        .parent()
        .unwrap()
        .join("helper.ets");
    project.host.open(Document::from_path(
        path_to_uri(&lower),
        &lower,
        1,
        "export const capHelper = 1;\n",
    ));
    let profile = project
        ._materialized
        .project_root()
        .join("build-profile.json5");
    let original = project
        .host
        .snapshot()
        .file_input(&profile)
        .expect("published profile")
        .text
        .text()
        .to_string();
    let mut config: serde_json::Value = json5::from_str(&original).expect("valid project JSON5");
    for strict in [false, true, false] {
        config["app"]["products"] = serde_json::json!([{
            "name": "default", "buildOption": {"strictMode": {"caseSensitiveCheck": strict}}
        }]);
        let mut transaction = InputTransaction::new();
        transaction.set_file(
            &profile,
            Arc::from(serde_json::to_string(&config).unwrap()),
            None,
            None,
        );
        project.host.apply(transaction);
        let snapshot = project.host.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        let from = graph.load_uri(&project.uri).expect("page");
        for _ in 0..2 {
            let resolved = graph.resolve_specifier(&from, "./Helper", Default::default());
            assert!(resolved.is_some());
            let wrong_case = graph.resolve_specifier(&from, "./helper", Default::default());
            assert_eq!(
                wrong_case.is_some(),
                !strict,
                "the cached setting belongs to this snapshot, including overlay spelling checks"
            );
        }
        assert_eq!(snapshot.project.case_sensitive_check(&graph.view()), strict);
    }
}

/// Installed package implementation files must not claim the shared
/// declaration before the package's public re-export is considered.
#[test]
fn public_package_entry_wins_over_its_internal_declaration_at_the_cap() {
    let source = "const probe = AegAes;\n";
    let fixture = package_entry_fixture();
    let project = project(source, fixture);
    let outcome = select(&project, "AegAes", 1);
    assert_eq!(names(&outcome), ["AegAesCbc"]);
    assert_eq!(outcome.items[0].specifier, "@vendor/aegis");
    assert!(
        outcome.complete,
        "the public and internal routes are one offer"
    );
    assert_eq!(project.host.snapshot().provider_reads(), 0);
}

fn package_entry_fixture() -> SdkFixture {
    SdkFixture::new()
        .project_file(
            "entry/oh-package.json5",
            r#"{ name: "entry", dependencies: { "@vendor/aegis": "1.0.0" } }"#,
        )
        .project_file(
            "entry/oh_modules/@vendor/aegis/oh-package.json5",
            r#"{ name: "@vendor/aegis", types: "index.d.ts", version: "1.0.0" }"#,
        )
        .project_file(
            "entry/oh_modules/@vendor/aegis/index.d.ts",
            "export { AegAesCbc } from './src/implementation';\n",
        )
        .project_file(
            "entry/oh_modules/@vendor/aegis/src/implementation.d.ts",
            "export declare const marker: number;\nexport declare class AegAesCbc {}\nexport declare class HiddenAeg {}\n",
        )
}

#[test]
fn package_entry_collapse_is_correct_at_zero_and_every_sufficient_cap() {
    let project = project("const probe = AegAes;\n", package_entry_fixture());
    let empty = select(&project, "AegAes", 0);
    assert!(empty.items.is_empty());
    assert!(!empty.complete);
    for cap in [1, 2, 8] {
        let answer = select(&project, "AegAes", cap);
        assert_eq!(names(&answer), ["AegAesCbc"]);
        assert_eq!(answer.items[0].specifier, "@vendor/aegis");
        assert!(answer.complete);
    }
}

#[test]
fn directly_imported_package_internal_keeps_its_preference() {
    let source = "import { marker } from '../../../../oh_modules/@vendor/aegis/src/implementation';\nconst probe = AegAes;\n";
    let project = project(source, package_entry_fixture());
    let answer = select(&project, "AegAes", 1);
    assert_eq!(names(&answer), ["AegAesCbc"]);
    assert_eq!(answer.items[0].tier, ImportTier::Direct);
    assert_eq!(
        answer.items[0].specifier,
        "@vendor/aegis/src/implementation"
    );
    assert!(answer.complete);
}

#[test]
fn versioned_internal_only_export_uses_a_verified_package_subpath() {
    let source = "const probe = HiddenAeg;\n";
    let project = project(source, package_entry_fixture());
    let snapshot = project.host.snapshot();
    let at = position_at(source, offset_of(source, "HiddenAeg", 0) + 9);
    let items = import_items(&completion(&snapshot, &project.uri, at));
    let item = items
        .iter()
        .find(|item| item.label == "HiddenAeg")
        .expect("internal export is available from the declared installation");
    assert_eq!(item_specifier(item), "@vendor/aegis/src/implementation");
    let resolved = arkts_lsp::features::completion::resolve(&snapshot, item.clone());
    assert_eq!(item_specifier(&resolved), item_specifier(item));
    assert_eq!(snapshot.provider_reads(), 0);
}

#[test]
fn package_implementation_development_keeps_same_directory_imports() {
    let source = "const probe = HiddenAeg;\n";
    let mut project = project(
        "const original = 0;\n",
        package_entry_fixture()
            .project_file("entry/oh_modules/@vendor/aegis/src/consumer.ets", source),
    );
    let path = project
        ._materialized
        .project_root()
        .join("entry/oh_modules/@vendor/aegis/src/consumer.ets");
    project.uri = path_to_uri(&path);
    project
        .host
        .open(Document::from_path(project.uri.clone(), &path, 1, source));
    project.host.prepare_import_surface(&path);
    let answer = select(&project, "HiddenAeg", 1);
    assert_eq!(names(&answer), ["HiddenAeg"]);
    assert_eq!(answer.items[0].tier, ImportTier::SameDirectory);
    assert_eq!(answer.items[0].specifier, "./implementation");
}

#[test]
fn undeclared_package_internal_cannot_bypass_visibility_as_a_source_file() {
    let source = "const probe = HiddenAeg;\n";
    let mut project = project(
        source,
        package_entry_fixture().project_file(
            "entry/oh-package.json5",
            r#"{ name: "entry", dependencies: {} }"#,
        ),
    );
    let path = project
        ._materialized
        .project_root()
        .join("entry/oh_modules/@vendor/aegis/src/implementation.d.ts");
    let mut transaction = arkts_lsp::base_db::InputTransaction::new();
    transaction.set_file(
        path,
        Arc::from("export declare class HiddenAeg {}\n"),
        None,
        None,
    );
    project.host.apply(transaction);
    let snapshot = project.host.snapshot();
    let at = position_at(source, offset_of(source, "HiddenAeg", 0) + 9);
    assert!(
        !completion(&snapshot, &project.uri, at)
            .iter()
            .any(|item| item.label == "HiddenAeg")
    );
}

#[test]
fn package_consumer_uses_its_nested_copy_for_public_and_internal_exports() {
    let source = "const probe = AegAes;\n";
    let fixture = package_entry_fixture()
        .project_file(
            "entry/oh-package.json5",
            r#"{ name: "entry", dependencies: { "@vendor/aegis": "1.0.0", host: "1.0.0" } }"#,
        )
        .project_file(
            "entry/oh_modules/host/oh-package.json5",
            r#"{ name: "host", version: "1.0.0", types: "index.d.ts", dependencies: { "@vendor/aegis": "2.0.0" } }"#,
        )
        .project_file("entry/oh_modules/host/index.d.ts", "export declare const hostValue: number;\n")
        .project_file("entry/oh_modules/host/src/consumer.ets", source)
        .project_file(
            "entry/oh_modules/host/oh_modules/@vendor/aegis/oh-package.json5",
            r#"{ name: "@vendor/aegis", version: "2.0.0", types: "index.d.ts" }"#,
        )
        .project_file(
            "entry/oh_modules/host/oh_modules/@vendor/aegis/index.d.ts",
            "export { AegAesCbc } from './src/implementation';\n",
        )
        .project_file(
            "entry/oh_modules/host/oh_modules/@vendor/aegis/src/implementation.d.ts",
            "export declare class AegAesCbc { nested: number; }\nexport declare class HiddenAeg {}\n",
        );
    let mut project = project("const original = 0;\n", fixture);
    let path = project
        ._materialized
        .project_root()
        .join("entry/oh_modules/host/src/consumer.ets");
    project.uri = path_to_uri(&path);
    project
        .host
        .open(Document::from_path(project.uri.clone(), &path, 1, source));
    project.host.prepare_import_surface(&path);
    let snapshot = project.host.snapshot();
    let at = position_at(source, offset_of(source, "AegAes", 0) + 6);
    assert!(
        !completion(&snapshot, &project.uri, at)
            .iter()
            .any(|item| item.label == "AegAesCbc"),
        "unpublished nested entry must not fall back to the other installation"
    );
    // This test pins the query's entity selection; a bounded load publishes
    // the nested entry and its re-exports before the pure query can offer it.
    let nested = project
        ._materialized
        .project_root()
        .join("entry/oh_modules/host/oh_modules/@vendor/aegis/index.d.ts");
    project.host.load_reachable(&[nested]);
    let snapshot = project.host.snapshot();
    let at = position_at(source, offset_of(source, "AegAes", 0) + 6);
    let items = import_items(&completion(&snapshot, &project.uri, at));
    let public: Vec<_> = items
        .iter()
        .filter(|item| item.label == "AegAesCbc")
        .collect();
    if public.len() != 1 {
        let plan = snapshot.dependency_plan();
        let owner = plan.packages().package_for_file(&path);
        let graph = ModuleGraph::new(&snapshot);
        let from = graph.load_uri(&project.uri).expect("consumer");
        let resolved = graph.resolve_specifier(
            &from,
            "@vendor/aegis",
            arkts_lsp::text::TextRange::empty(0u32.into()),
        );
        let modules: Vec<_> = snapshot
            .import_catalog()
            .modules()
            .iter()
            .filter(|module| module.target.to_string_lossy().contains("aegis"))
            .map(|module| {
                (
                    module.target.clone(),
                    module.identity.clone(),
                    module
                        .exports
                        .iter()
                        .map(|e| e.exported_name.clone())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        panic!(
            "public={public:?}, owner={owner:?}, declared={:?}, resolved={resolved:?}, modules={modules:?}",
            owner.and_then(|owner| plan.package_declared(owner))
        );
    }
    assert_eq!(item_specifier(public[0]), "@vendor/aegis");
    let declaration = public[0].data.as_ref().expect("data")["declaration"]["path"]
        .as_str()
        .expect("declaration path");
    let declaration = declaration.replace('\\', "/");
    assert!(
        declaration.contains("/host/oh_modules/@vendor/aegis/"),
        "the nested copy must win: {declaration}"
    );

    let source = "const probe = HiddenAeg;\n";
    project
        .host
        .open(Document::from_path(project.uri.clone(), &path, 2, source));
    project.host.prepare_import_surface(&path);
    let snapshot = project.host.snapshot();
    let at = position_at(source, offset_of(source, "HiddenAeg", 0) + 9);
    let items = import_items(&completion(&snapshot, &project.uri, at));
    let internal: Vec<_> = items
        .iter()
        .filter(|item| item.label == "HiddenAeg")
        .collect();
    assert_eq!(internal.len(), 1);
    assert_eq!(
        item_specifier(internal[0]),
        "@vendor/aegis/src/implementation"
    );
    let declaration = internal[0].data.as_ref().expect("data")["declaration"]["path"]
        .as_str()
        .expect("declaration path");
    let declaration = declaration.replace('\\', "/");
    assert!(declaration.contains("/host/oh_modules/@vendor/aegis/"));
    assert_eq!(snapshot.provider_reads(), 0);
}

#[test]
fn public_package_import_is_shared_by_completion_resolve_and_quickfix() {
    let source = "const probe = AegAesCbc;\n";
    let project = project(source, package_entry_fixture());
    let snapshot = project.host.snapshot();
    let start = position_at(source, offset_of(source, "AegAesCbc", 0));
    let end = position_at(source, offset_of(source, "AegAesCbc", 0) + 9);
    let items = import_items(&completion(&snapshot, &project.uri, end));
    let item = items
        .into_iter()
        .find(|item| item.label == "AegAesCbc")
        .expect("completion");
    assert_eq!(item_specifier(&item), "@vendor/aegis");
    let resolved = arkts_lsp::features::completion::resolve(&snapshot, item);
    assert_eq!(item_specifier(&resolved), "@vendor/aegis");
    let actions = arkts_lsp::features::code_action::code_actions(
        &snapshot,
        &project.uri,
        lsp_types::Range { start, end },
        None,
    );
    let changes: Vec<_> = actions
        .iter()
        .filter_map(|a| a.edit.as_ref())
        .filter_map(|e| e.changes.as_ref())
        .flat_map(|c| c.values())
        .flatten()
        .map(|e| e.new_text.as_str())
        .collect();
    assert!(
        changes
            .iter()
            .any(|text| text.contains("from '@vendor/aegis'")),
        "quickfix must use the public package: {changes:?}"
    );
    assert!(!changes.iter().any(|text| text.contains("oh_modules")));
}

#[test]
fn review_new_install_under_a_standing_plan_cannot_bypass_declared_visibility() {
    use arkts_lsp::base_db::{DirListing, InputTransaction};
    let source = "const probe = LeakFresh;\n";
    let mut project = project(
        source,
        SdkFixture::new().project_file(
            "entry/oh-package.json5",
            r#"{ name: "entry", dependencies: {} }"#,
        ),
    );
    let root = project
        ._materialized
        .project_root()
        .join("entry/oh_modules");
    let installed = root.join("fresh");
    let manifest = installed.join("oh-package.json5");
    let entry = installed.join("index.d.ts");
    let mut transaction = InputTransaction::new();
    transaction.set_dir(
        &root,
        DirListing::new(vec![], vec![installed.clone()], vec![]),
    );
    transaction.set_dir(
        &installed,
        DirListing::new(vec![manifest.clone(), entry.clone()], vec![], vec![]),
    );
    transaction.set_file(
        manifest,
        Arc::from(r#"{ name: "fresh", version: "1.0.0", types: "index.d.ts" }"#),
        None,
        None,
    );
    transaction.set_file(
        &entry,
        Arc::from("export declare class LeakFresh {}\n"),
        None,
        None,
    );
    project.host.apply(transaction);
    let snapshot = project.host.snapshot();
    assert!(
        snapshot
            .resolution_packages()
            .package_for_file(&entry)
            .is_some()
    );
    assert!(
        snapshot
            .dependency_plan()
            .packages()
            .package_for_file(&entry)
            .is_none()
    );
    let at = position_at(source, offset_of(source, "LeakFresh", 0) + 9);
    let answer = completion(&snapshot, &project.uri, at);
    assert!(
        !answer.iter().any(|item| item.label == "LeakFresh"),
        "standing declared visibility must not offer new package as a relative source file: {answer:?}"
    );
}

#[test]
fn newly_installed_declared_internal_export_uses_current_install_facts() {
    use arkts_lsp::base_db::{DirListing, InputTransaction};
    let source = "const probe = HiddenFresh;\n";
    let mut project = project(
        source,
        SdkFixture::new().project_file(
            "entry/oh-package.json5",
            r#"{ name: "entry", dependencies: { fresh: "1.0.0" } }"#,
        ),
    );
    let root = project
        ._materialized
        .project_root()
        .join("entry/oh_modules");
    let installed = root.join("fresh");
    let manifest = installed.join("oh-package.json5");
    let entry = installed.join("index.d.ts");
    let internal = installed.join("implementation.d.ts");
    let mut transaction = InputTransaction::new();
    transaction.set_dir(
        &root,
        DirListing::new(vec![], vec![installed.clone()], vec![]),
    );
    transaction.set_dir(
        &installed,
        DirListing::new(
            vec![manifest.clone(), entry.clone(), internal.clone()],
            vec![],
            vec![],
        ),
    );
    transaction.set_file(
        manifest,
        Arc::from(r#"{ name: "fresh", version: "1.0.0", types: "index.d.ts" }"#),
        None,
        None,
    );
    transaction.set_file(
        &entry,
        Arc::from("export declare const publicValue: number;\n"),
        None,
        None,
    );
    transaction.set_file(
        &internal,
        Arc::from("export declare class HiddenFresh {}\n"),
        None,
        None,
    );
    project.host.apply(transaction);
    let snapshot = project.host.snapshot();
    assert!(snapshot.dependency_plan().is_declared("entry", "fresh"));
    assert!(
        snapshot
            .dependency_plan()
            .packages()
            .resolve("entry", "fresh")
            .is_none()
    );
    let at = position_at(source, offset_of(source, "HiddenFresh", 0) + 11);
    let items = completion(&snapshot, &project.uri, at);
    let item = items
        .iter()
        .find(|item| item.label == "HiddenFresh")
        .expect("the newly installed declared package is not hidden by old install metadata");
    assert_eq!(item_specifier(item), "fresh/implementation");
    assert_eq!(snapshot.provider_reads(), 0);
}
