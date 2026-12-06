//! The persistent, sharded public-surface index.
//!
//! # What this pins
//!
//!  asks for a generation the whole-project completion surface can be
//! read from, with a lifecycle that never answers a stale or half-built index.
//! The batches below are the contract's own:
//!
//! * **success** — a cold build, a warm load that answers exactly the live
//!   catalog, a single-file incremental rebuild, a cross-module `export *`
//!   barrel, and an SDK kit barrel with its public specifier;
//! * **boundary** — same-name value/type spaces, a cyclic `export *`, and a
//!   module past the export cap;
//! * **failure** — a stale identity, a corrupt or truncated file, a missing
//!   shard, an unreadable store, a failed publication: each is refused, and the
//!   only fallback is an exact rebuild from source;
//! * **cleanup** — a failed publish leaves no partial generation, and the last
//!   reference to a generation reclaims its directory;
//! * **caps** — a capped candidate page can never hide a declaration: iterating
//!   the refinement it returns reaches every match;
//! * **query path** — reading the index performs no provider read, and a
//!   cancelled rebuild produces nothing that could be published.
//!
//! Nothing here asserts a wall time. The deterministic gates are digests,
//! checksums, counts and flags.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::catalog::ImportCatalog;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{FsLoaderIo, path_key};
use arkts_lsp::index::identity::IndexIdentity;
use arkts_lsp::index::persistent::{
    CancelFlag, Cancelled, IndexBuild, IndexUnusable, SurfaceIndex,
};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;

// ---------------------------------------------------------------- fixtures

/// A temporary project tree with a preloaded host over it.
struct Fixture {
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let corpus = Corpus::generate(CorpusSpec {
            modules: 2,
            files_per_module: 3,
            damaged: 0,
        });
        let temp = tempfile::TempDir::new().expect("temporary project directory");
        // Windows temp paths arrive as the 8.3 spelling (`RUNNER~1`) while
        // canonicalized roots use the long spelling. The index keys paths
        // lexically, so the fixture must use the same spelling on both sides.
        let root = arkts_lsp::text::normalize_path_spelling(temp.path().canonicalize().unwrap());
        corpus.write(&root).expect("write the synthetic project");
        Fixture { root, _temp: temp }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Write (or replace) a project file.
    fn write(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent directory");
        }
        std::fs::write(&path, text).expect("write the project file");
    }

    /// A host over the tree as it is now, preloaded.
    fn host(&self) -> AnalysisHost {
        let project = Arc::new(ProjectModel::discover(&self.root).expect("discover the project"));
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.preload_project();
        host
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host().snapshot()
    }
}

/// The live catalog for a snapshot, built the way a request builds it.
fn live_catalog(snapshot: &AnalysisSnapshot) -> Arc<ImportCatalog> {
    snapshot.import_catalog()
}

/// The module rows of an index and of a live catalog, as comparable values.
fn modules_of(index: &SurfaceIndex) -> Vec<arkts_lsp::analysis::imports::catalog::CatalogModule> {
    index.catalog().modules().to_vec()
}

/// A compact projection of a module list: the comparable facts without the
/// megabytes of export rows a failure would otherwise print.
fn summary(
    modules: &[arkts_lsp::analysis::imports::catalog::CatalogModule],
) -> Vec<(String, usize, bool)> {
    modules
        .iter()
        .map(|module| {
            (
                module.target.display().to_string(),
                module.exports.len(),
                module.complete,
            )
        })
        .collect()
}

/// A compact projection of an export list.
fn export_summary(
    exports: &[arkts_lsp::analysis::imports::catalog::CatalogExport],
) -> Vec<(String, u8, u8)> {
    exports
        .iter()
        .map(|export| {
            (
                export.exported_name.clone(),
                export.kind.tag(),
                export.spaces.bits(),
            )
        })
        .collect()
}

/// This generation's manifest, through the public rows it exposes.
fn index_manifest(index: &SurfaceIndex) -> arkts_lsp::index::shard::Manifest {
    arkts_lsp::index::shard::Manifest {
        identity: index.identity().clone(),
        files: index.file_rows().values().cloned().collect(),
        shards: index
            .shard_checksums()
            .into_iter()
            .map(|(bucket, checksum)| arkts_lsp::index::shard::ShardEntry {
                bucket,
                modules: index
                    .modules()
                    .filter(|row| arkts_lsp::index::shard::bucket_of(&row.target) == bucket)
                    .count(),
                bytes: 0,
                checksum,
            })
            .collect(),
        coverage: index.coverage().clone(),
        stats: index.stats().clone(),
    }
}

fn temp_store() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("temporary index store")
}

// ---------------------------------------------------------------- success

#[test]
fn a_cold_build_survives_a_round_trip_and_answers_the_live_catalog() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let live = live_catalog(&snapshot);

    let build = SurfaceIndex::build(&snapshot);
    assert!(build.report.cold);
    assert!(
        build.index.module_count() > 0,
        "the project indexed modules"
    );

    let store = temp_store();
    let published = build.index.publish(store.path()).expect("publish");
    assert!(!published.already_present);
    assert!(published.bytes > 0);
    assert!(published.directory.is_dir());

    let loaded = SurfaceIndex::load(store.path(), build.index.identity()).expect("load");
    assert!(loaded.mapped_bytes() > 0, "the generation is mapped back");
    assert_eq!(
        summary(&modules_of(&loaded)),
        summary(live.modules()),
        "a warm load answers exactly the live catalog's modules"
    );
    assert_eq!(loaded.stats().modules, live.stats().modules);
    assert_eq!(loaded.stats().declarations, live.stats().exports);
    assert_eq!(loaded.coverage().complete, live.coverage().complete);
    assert_eq!(
        loaded.coverage().module_list_complete,
        live.coverage().module_list_complete
    );

    // The catalog view is the same facts without a graph.
    let warm = loaded.catalog();
    assert_eq!(summary(warm.modules()), summary(live.modules()));
    for (warm, live) in warm.modules().iter().zip(live.modules()) {
        assert_eq!(
            export_summary(&warm.exports),
            export_summary(&live.exports),
            "{} publishes the same surface",
            warm.target.display()
        );
    }
}

#[test]
fn a_body_only_edit_rebuilds_nothing() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    // A **length-preserving** body edit: every declaration's surface — its
    // name, kind, spaces, signature and source range — is untouched.
    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    let edited = original.replace("let sum = 0;", "let sum = 1;");
    assert_ne!(edited, original, "the edit changed the body");
    assert_eq!(edited.len(), original.len(), "and not its length");
    fixture.write("common/src/main/ets/unit_0_000.ets", &edited);

    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(!build.report.cold);
    assert_eq!(build.report.dirty_files, 0, "no surface moved");
    assert_eq!(build.report.rebuilt_modules, 0, "no module was rebuilt");
    assert_eq!(
        build.report.reused_modules,
        first.module_count(),
        "every module row was reused"
    );
    assert_eq!(
        build.report.reextracted_files, 1,
        "exactly the edited file was re-lowered to compare its surface"
    );
    assert!(
        build.report.reused_files + 1 >= build.index.file_rows().len(),
        "the other files were not even lowered"
    );
    assert_eq!(
        build.index.shard_checksums(),
        first.shard_checksums(),
        "every shard is byte-identical to the previous generation's"
    );
    assert_eq!(
        build.index.candidates("", usize::MAX).rows,
        first.candidates("", usize::MAX).rows,
        "the candidate set did not move"
    );
}

/// A body edit that **changes the file's length** moves every later
/// declaration's source range, and a range is part of the recorded surface (it
/// is what `resolve` hands back). The edited file's own module is therefore
/// rebuilt — and only that module: every other shard keeps its bytes. This is
/// the honest boundary of "a body-only edit rebuilds nothing".
#[test]
fn a_length_changing_body_edit_rebuilds_only_the_edited_modules_shard() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        &original.replace("let sum = 0;", "let sum = 00;"),
    );

    let build = SurfaceIndex::rebuild(&fixture.snapshot(), Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.dirty_files, 1,
        "the recorded ranges of the edited file moved"
    );
    assert!(
        build.report.reused_modules > 0,
        "the modules that never consumed the file were reused"
    );
    let before = first.shard_checksums();
    let after = build.index.shard_checksums();
    assert!(
        after
            .iter()
            .filter(|(bucket, checksum)| before.get(bucket) == Some(checksum))
            .count()
            > 0,
        "the untouched shards are byte-identical"
    );
    assert_eq!(
        summary(&modules_of(&build.index)),
        summary(live_catalog(&fixture.snapshot()).modules()),
        "and the rebuilt rows still agree with the live build"
    );
}

#[test]
fn a_surface_edit_rebuilds_only_the_affected_shards() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        &format!("{original}\nexport const AddedByTheEdit = 1;\n"),
    );

    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(!build.report.cold);
    assert!(build.report.dirty_files >= 1, "the surface moved");
    assert!(build.report.rebuilt_modules >= 1);
    assert!(
        build.report.reused_modules > 0,
        "the modules that never consumed the file were reused"
    );

    let before = first.shard_checksums();
    let after = build.index.shard_checksums();
    let unchanged = after
        .iter()
        .filter(|(bucket, checksum)| before.get(bucket) == Some(checksum))
        .count();
    assert!(
        unchanged > 0,
        "at least one shard kept its bytes: {before:?} vs {after:?}"
    );
    assert_eq!(build.report.reused_shards, unchanged);
    assert!(
        build
            .index
            .candidates("AddedByTheEdit", 16)
            .rows
            .iter()
            .any(|row| row.name == "AddedByTheEdit"),
        "the new declaration is discoverable through the index"
    );
}

#[test]
fn a_cross_module_reexport_is_indexed_with_its_consumed_surface() {
    let fixture = Fixture::new();
    // A barrel that re-exports another module's whole surface.
    fixture.write(
        "feature1/src/main/ets/barrel.ets",
        "export * from '../../../../common/src/main/ets/unit_0_000';\n",
    );
    let snapshot = fixture.snapshot();
    let live = live_catalog(&snapshot);
    let index = SurfaceIndex::build(&snapshot).index;

    let barrel = fixture.path("feature1/src/main/ets/barrel.ets");
    let barrel = index
        .module(&barrel)
        .expect("the barrel is indexed as a module");
    assert!(
        barrel
            .exports
            .iter()
            .any(|export| export.exported_name == "Widget_0_000"),
        "the star-expanded surface carries the target's names"
    );
    assert!(
        barrel.consumed.len() >= 2,
        "the barrel consumed its own file and the re-exported target"
    );
    assert_eq!(summary(&modules_of(&index)), summary(live.modules()));
}

#[test]
fn an_sdk_kit_barrel_is_indexed_with_its_public_specifier() {
    let materialized = SdkFixture::kit_import()
        .materialize()
        .expect("materialize the fixture");
    let project =
        Arc::new(ProjectModel::discover(&materialized.project_root).expect("discover the project"));
    let sdk = Arc::new(SdkModel::load(&FsLoaderIo, materialized.sdk_root.clone()));
    let mut host = AnalysisHost::new(project, sdk);
    host.preload_project();
    let snapshot = host.snapshot();

    let index = SurfaceIndex::build(&snapshot).index;
    let kit = index
        .modules()
        .find(|row| {
            matches!(&row.identity, arkts_lsp::analysis::imports::catalog::ModuleIdentity::Sdk(name) if name == "@kit.ExampleKit")
        })
        .expect("the kit barrel is indexed");
    assert_eq!(kit.entry_specifier.as_deref(), Some("@kit.ExampleKit"));
    assert!(
        kit.exports
            .iter()
            .any(|export| export.exported_name == "ability"),
        "the kit's forwarded name is published"
    );
    assert_eq!(
        summary(&modules_of(&index)),
        summary(live_catalog(&snapshot).modules()),
        "the SDK surface matches the live catalog"
    );

    // The generation survives a round trip with an SDK in its identity.
    let store = temp_store();
    index.publish(store.path()).expect("publish");
    let loaded = SurfaceIndex::load(store.path(), index.identity()).expect("load");
    assert_eq!(summary(&modules_of(&loaded)), summary(&modules_of(&index)));
}

// ---------------------------------------------------------------- boundary

#[test]
fn a_same_name_value_and_type_space_is_carried_exactly() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/spaces.ets",
        "export interface Twin { readonly id: number; }\nexport const Twin = 1;\nexport type { Twin as Alias };\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let path = fixture.path("common/src/main/ets/spaces.ets");
    let module = index.module(&path).expect("the file is a module");
    let twins: Vec<_> = module
        .exports
        .iter()
        .filter(|export| export.exported_name == "Twin")
        .collect();
    // One name is one published row: the catalog's export table keys by name and
    // the **first** declaration wins, so a same-name value/type pair publishes
    // the first one's meaning. The index must carry exactly that — and the
    // round trip below proves the encoding neither loses the spaces nor invents
    // the other declaration's.
    assert_eq!(twins.len(), 1, "one name is one row: {twins:?}");
    assert_eq!(
        twins[0].spaces.bits(),
        arkts_lsp::analysis::item_tree::SymbolSpaces::TYPE.bits(),
        "the interface is declared first, so its type meaning is what is published"
    );
    assert_eq!(
        summary(&modules_of(&index)),
        summary(live_catalog(&snapshot).modules())
    );

    // The same project with the **value** declaration first publishes the value
    // meaning instead: the row is the first declaration, not a merge.
    fixture.write(
        "common/src/main/ets/spaces.ets",
        "export const Twin = 1;\nexport interface Twin { readonly id: number; }\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let module = index.module(&path).expect("the file is a module");
    let twins: Vec<_> = module
        .exports
        .iter()
        .filter(|export| export.exported_name == "Twin")
        .collect();
    assert_eq!(twins.len(), 1);
    assert_eq!(
        twins[0].spaces.bits(),
        arkts_lsp::analysis::item_tree::SymbolSpaces::VALUE.bits(),
        "now the const is declared first"
    );
    assert_eq!(
        summary(&modules_of(&index)),
        summary(live_catalog(&snapshot).modules())
    );

    // And the round trip preserves it.
    let store = temp_store();
    index.publish(store.path()).expect("publish");
    let loaded = SurfaceIndex::load(store.path(), index.identity()).expect("load");
    assert_eq!(
        export_summary(
            &loaded
                .module(&path)
                .expect("the loaded module exists")
                .exports
        ),
        export_summary(&module.exports),
        "the encoded row carries the same name, kind and spaces"
    );
}

#[test]
fn a_cyclic_reexport_terminates_and_is_indexed() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/cycle_a.ets",
        "export * from './cycle_b';\nexport const A = 1;\n",
    );
    fixture.write(
        "common/src/main/ets/cycle_b.ets",
        "export * from './cycle_a';\nexport const B = 2;\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    for name in ["cycle_a.ets", "cycle_b.ets"] {
        let path = fixture.path(&format!("common/src/main/ets/{name}"));
        assert!(
            index.module(&path).is_some(),
            "{name} is indexed despite the cycle"
        );
    }
    assert_eq!(modules_of(&index), live_catalog(&snapshot).modules());
}

#[test]
fn a_module_past_the_export_cap_is_recorded_as_incomplete() {
    let fixture = Fixture::new();
    // 4200 exported declarations: past the catalog's 4096-entry module cap.
    let mut text = String::new();
    for index in 0..4200 {
        text.push_str(&format!("export const Name{index} = {index};\n"));
    }
    fixture.write("common/src/main/ets/wide.ets", &text);

    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let path = fixture.path("common/src/main/ets/wide.ets");
    let module = index.module(&path).expect("the wide module is indexed");
    assert!(!module.complete, "the export cap was reached");
    assert_eq!(module.exports.len(), 4096, "the cap is the published count");
    assert!(
        !index.coverage().complete,
        "an incomplete module makes the whole generation incomplete"
    );
    assert_eq!(modules_of(&index), live_catalog(&snapshot).modules());
}

// ---------------------------------------------------------------- caps

#[test]
fn a_capped_candidate_page_can_never_hide_a_declaration() {
    let fixture = Fixture::new();
    let mut text = String::new();
    for index in 0..600 {
        text.push_str(&format!("export const Capped{index:03} = {index};\n"));
    }
    fixture.write("common/src/main/ets/capped.ets", &text);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let all: BTreeSet<String> = index
        .candidates("Capped", usize::MAX)
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert_eq!(all.len(), 600, "every capped declaration is discoverable");

    // Enumerate the capped surface by following cursors: the union of the
    // pages is exactly the full set, in ceil(matches / cap) pages.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut page = index.candidates("Capped", 128);
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages < 100, "the cursor walk must terminate");
        seen.extend(page.rows.iter().map(|row| row.name.clone()));
        if !page.truncated {
            break;
        }
        let cursor = page.cursor.clone().expect("a truncated page has a cursor");
        page = index.candidates_after("Capped", &cursor, 128);
    }
    assert_eq!(pages, 5, "600 matches in pages of 128");
    assert_eq!(seen, all, "the cursor walk reaches every match");

    // A client that only speaks prefixes is not stuck either: the query is a
    // pure function of the prefix, so narrowing it — exactly what a user does
    // by typing more of the name — reaches the declaration the wide, capped
    // query could not list in one page.
    let deep = "Capped555";
    let wide = index.candidates("Capped", 128);
    assert!(wide.truncated, "the wide query was capped");
    assert!(
        !wide.rows.iter().any(|row| row.name == deep),
        "and it did not reach the deep name"
    );
    let narrowed = index.candidates("Capped5", 128);
    assert!(
        narrowed.rows.iter().any(|row| row.name == deep),
        "narrowing the prefix finds it: {}",
        narrowed.rows.len()
    );
    let exact = index.candidates(deep, 128);
    assert_eq!(
        exact.rows.len(),
        1,
        "the exact name answers exactly one row"
    );
    assert_eq!(exact.rows[0].name, deep);
    assert!(!exact.truncated, "a single-row page is not truncated");
}

// ---------------------------------------------------------------- failure

#[test]
fn a_stale_identity_and_a_missing_store_are_refused() {
    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    index.publish(store.path()).expect("publish");

    // The generation's directory name is the identity digest, so a moved
    // identity finds no generation at all: the refusal is structural, and the
    // manifest's own identity check (a second, independent guard) is unit
    // tested in `index::identity` and exercised below through the manifest.
    let mut stale = index.identity().clone();
    stale.config = "moved".to_owned();
    assert_eq!(
        SurfaceIndex::load(store.path(), &stale).err(),
        Some(IndexUnusable::Missing),
        "a moved identity has no generation to load"
    );
    assert_eq!(stale.first_difference(index.identity()), Some("config"));

    let mut moved_build = index.identity().clone();
    moved_build.build = "another build".to_owned();
    assert_eq!(
        SurfaceIndex::load(store.path(), &moved_build).err(),
        Some(IndexUnusable::Missing)
    );
    assert_eq!(
        moved_build.first_difference(index.identity()),
        Some("build")
    );

    // The manifest's identity check is what a hand-written manifest would trip:
    // encode this generation's manifest under another identity's name and load
    // it by that name.
    let other = IndexIdentity {
        build: "another build".to_owned(),
        ..index.identity().clone()
    };
    let directory = store.path().join(other.generation_name());
    std::fs::create_dir_all(&directory).expect("create the other generation's directory");
    let mut manifest = index_manifest(&index);
    manifest.identity = other.clone();
    std::fs::write(
        directory.join("manifest.bin"),
        arkts_lsp::index::shard::frame(&arkts_lsp::index::shard::encode_manifest(&manifest)),
    )
    .expect("write the hand-built manifest");
    assert!(
        matches!(
            SurfaceIndex::load(store.path(), &other),
            Err(IndexUnusable::Identity { .. } | IndexUnusable::ShardMissing { .. })
        ),
        "a manifest that does not carry the asked-for identity is refused"
    );

    let empty = temp_store();
    assert_eq!(
        SurfaceIndex::load(empty.path(), index.identity()).err(),
        Some(IndexUnusable::Missing)
    );
}

#[test]
fn a_corrupt_truncated_or_incomplete_generation_is_refused() {
    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    let published = index.publish(store.path()).expect("publish");
    let manifest = published.directory.join("manifest.bin");

    // A flipped byte inside the manifest: the checksum no longer matches.
    let mut bytes = std::fs::read(&manifest).expect("read the manifest");
    let at = bytes.len() / 2;
    bytes[at] ^= 0xff;
    std::fs::write(&manifest, &bytes).expect("corrupt the manifest");
    assert!(
        matches!(
            SurfaceIndex::load(store.path(), index.identity()),
            Err(IndexUnusable::Checksum { .. } | IndexUnusable::Corrupt { .. })
        ),
        "a corrupt manifest is refused"
    );

    // A truncated file: too short to hold a checksum.
    std::fs::write(&manifest, &bytes[..16]).expect("truncate the manifest");
    assert!(matches!(
        SurfaceIndex::load(store.path(), index.identity()),
        Err(IndexUnusable::Corrupt { .. })
    ));

    // A shard that is not the one the manifest recorded.
    index.publish(store.path()).expect("publish again");
    let shard = std::fs::read_dir(&published.directory)
        .expect("list the generation")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("shard-"))
        })
        .expect("a shard file exists");
    let mut shard_bytes = std::fs::read(&shard).expect("read the shard");
    let last = shard_bytes.len() - 1;
    shard_bytes[last] ^= 0xff;
    std::fs::write(&shard, &shard_bytes).expect("corrupt the shard");
    assert!(
        matches!(
            SurfaceIndex::load(store.path(), index.identity()),
            Err(IndexUnusable::ShardMismatch { .. })
        ),
        "a shard whose bytes moved is refused"
    );

    // A missing shard.
    std::fs::remove_file(&shard).expect("remove the shard");
    assert!(
        matches!(
            SurfaceIndex::load(store.path(), index.identity()),
            Err(IndexUnusable::ShardMissing { .. })
        ),
        "a missing shard is refused"
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_generation_is_refused_rather_than_trusted() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    let published = index.publish(store.path()).expect("publish");

    // A directory with no permissions: the manifest cannot be read.
    std::fs::set_permissions(&published.directory, std::fs::Permissions::from_mode(0o000))
        .expect("remove the permissions");
    let outcome = SurfaceIndex::load(store.path(), index.identity());
    std::fs::set_permissions(&published.directory, std::fs::Permissions::from_mode(0o700))
        .expect("restore the permissions");
    assert!(
        matches!(
            outcome,
            Err(IndexUnusable::Unreadable { .. } | IndexUnusable::Missing)
        ),
        "an unreadable generation is refused: {outcome:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_publish_leaves_no_partial_generation() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    // A read-only root: the temporary directory cannot be created inside it.
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o500))
        .expect("make the store read-only");
    let outcome = index.publish(store.path());
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o700))
        .expect("restore the store");
    assert!(outcome.is_err(), "a read-only store refuses the publish");

    let leftovers: Vec<PathBuf> = std::fs::read_dir(store.path())
        .expect("list the store")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".tmp-"))
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "a failed publish leaves no temporary directory: {leftovers:?}"
    );
    assert_eq!(
        SurfaceIndex::load(store.path(), index.identity()).err(),
        Some(IndexUnusable::Missing),
        "and no generation became visible"
    );
}

// ---------------------------------------------------------------- cleanup

/// The store keeps the generation a warm start needs: a reader never removes
/// it, and only a **newer** publication reclaims the one it supersedes.
#[test]
fn the_store_keeps_the_generation_a_warm_start_needs() {
    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    let published = index.publish(store.path()).expect("publish");
    let current = published.directory.clone();
    assert!(current.is_dir());

    // A reader dropping its handle must not remove the store's generation: the
    // next process has to find it.
    let loaded = SurfaceIndex::load(store.path(), index.identity()).expect("load");
    assert_eq!(loaded.store_directory(), Some(current.as_path()));
    drop(loaded);
    assert!(
        current.is_dir(),
        "the store's generation survives its reader"
    );
    assert!(
        SurfaceIndex::load(store.path(), index.identity()).is_ok(),
        "and a warm start finds it"
    );

    // A newer generation (a different identity: the project gained a file)
    // supersedes it, and the store ends up holding exactly the newer one.
    fixture.write("common/src/main/ets/added.ets", "export const Added = 1;\n");
    let newer = SurfaceIndex::build(&fixture.snapshot()).index;
    assert!(!newer.identity().matches(index.identity()));
    let second = newer.publish(store.path()).expect("publish the newer");
    assert_ne!(second.directory, current);
    assert!(!current.is_dir(), "the superseded generation was reclaimed");
    assert!(
        SurfaceIndex::load(store.path(), newer.identity()).is_ok(),
        "and the newer generation is what a warm start finds"
    );
}

#[test]
fn a_cancelled_rebuild_produces_nothing_to_publish() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        &format!("{original}\nexport const CancelledEdit = 1;\n"),
    );

    let cancel = CancelFlag::new();
    cancel.cancel();
    let outcome = SurfaceIndex::rebuild_with_cancel(&fixture.snapshot(), Some(&first), &cancel);
    assert!(outcome.is_err(), "a cancelled rebuild answers Cancelled");

    // Nothing was produced, so there is nothing a caller could publish: the
    // store is still empty.
    let store = temp_store();
    assert_eq!(
        SurfaceIndex::load(store.path(), first.identity()).err(),
        Some(IndexUnusable::Missing)
    );
}

// ---------------------------------------------------------------- query path

#[test]
fn reading_the_index_performs_no_provider_read() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let before = snapshot.provider_reads();
    let index = SurfaceIndex::build(&snapshot).index;
    assert_eq!(
        snapshot.provider_reads(),
        before,
        "building the index reads no provider input"
    );

    // The catalog view takes no snapshot at all: every answer is a row.
    let catalog = index.catalog();
    assert_eq!(catalog.stats().provider_reads, 0);
    let page = index.candidates("", 8);
    assert!(!page.rows.is_empty());

    let store = temp_store();
    index.publish(store.path()).expect("publish");
    let loaded = SurfaceIndex::load(store.path(), index.identity()).expect("load");
    assert_eq!(
        summary(loaded.catalog().modules()),
        summary(catalog.modules()),
        "a loaded generation needs no snapshot to answer"
    );
}

#[test]
fn the_identity_covers_the_structural_inputs_and_not_the_content() {
    let fixture = Fixture::new();
    let first = IndexIdentity::for_snapshot(&fixture.snapshot());

    // A body-only edit must not move the structural identity: that is what lets
    // the incremental path reuse the generation across it.
    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        &original.replace("return sum;", "return sum + 1;"),
    );
    let after_body = IndexIdentity::for_snapshot(&fixture.snapshot());
    assert!(
        first.matches(&after_body),
        "a body edit does not move the identity"
    );

    // A new file does: the structural set changed.
    fixture.write("common/src/main/ets/added.ets", "export const Added = 1;\n");
    let after_file = IndexIdentity::for_snapshot(&fixture.snapshot());
    assert!(!first.matches(&after_file));
    assert!(
        matches!(
            first.first_difference(&after_file),
            Some("config") | Some("project")
        ),
        "the structural identity moved: {:?}",
        first.first_difference(&after_file)
    );
}

/// The digest of a file's own surface is what invalidation keys on, so two
/// builds of an unchanged project must agree on it and a surface edit must move
/// it.
#[test]
fn the_file_surface_digests_are_stable_and_surface_sensitive() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let again = SurfaceIndex::build(&fixture.snapshot()).index;
    assert_eq!(
        first.shard_checksums(),
        again.shard_checksums(),
        "a second cold build is byte-identical"
    );

    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        &format!("{original}\nexport const SurfaceMoved = 1;\n"),
    );
    let moved = SurfaceIndex::build(&fixture.snapshot()).index;
    let before = first.file_rows().get(&path_key(&target)).expect("row");
    let after = moved.file_rows().get(&path_key(&target)).expect("row");
    assert_ne!(before.content, after.content, "the content moved");
    assert_ne!(before.surface, after.surface, "the surface moved");
}

// ------------------------------------------- module-list boundaries

/// A **new** source file moves the structural identity (the project's known
/// paths), so the generation is a cold exact rebuild — and its bytes, checksums
/// and file rows are a full build's.
#[test]
fn a_new_module_is_a_cold_exact_rebuild() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    fixture.write(
        "common/src/main/ets/added_module.ets",
        "export const AddedByLaterEdit = 1;\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.cold,
        "a new source path moves the structural identity: {:?}",
        build.report
    );
    assert!(
        build
            .index
            .module(&path_key(
                &fixture.path("common/src/main/ets/added_module.ets")
            ))
            .is_some(),
        "the new module is indexed"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A **removed** source file moves the structural identity too: the rebuild is
/// cold, the module row is gone, and the result is a full build of the
/// remaining tree, byte for byte.
#[test]
fn a_removed_module_is_a_cold_exact_rebuild() {
    let fixture = Fixture::new();
    let removed = fixture.path("feature1/src/main/ets/unit_1_002.ets");
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    assert!(
        first.module(&path_key(&removed)).is_some(),
        "the fixture indexes the module before it is removed"
    );
    std::fs::remove_file(&removed).expect("remove the module");
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.cold,
        "a removed source path moves the structural identity: {:?}",
        build.report
    );
    assert!(
        build.index.module(&path_key(&removed)).is_none(),
        "the removed module is gone from the generation"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

// ---------------------------------------------------------------- scale

/// The 10k-scale index report, opt-in because it builds a ten-thousand-file
/// corpus and indexes it.
///
/// It is requested with `HAPX_INDEX_LAYER=10k`; without the request it prints
/// the opt-in skip line and returns, so the default `cargo test` never pays for
/// it. The assertions are deterministic — module parity with the live catalog,
/// byte-identity between a cold build and a warm load, and the retained bytes
/// per declaration — never a wall time.
#[test]
fn the_scale_corpus_indexes_linearly_and_a_warm_load_matches() {
    // The 10k layer is the default opt-in; 50k is the performance layer the
    // issue's manual-evidence clause asks about, and it is requested with
    // `HAPX_INDEX_LAYER=50k`.
    let layer = match std::env::var("HAPX_INDEX_LAYER").as_deref() {
        Ok("10k") => 10_000,
        Ok("50k") => 50_000,
        Ok("100k") => 100_000,
        _ => {
            arkts_lsp_test_support::optin::skip(
                "the index scale report is requested with HAPX_INDEX_LAYER=10k, 50k or 100k",
            );
            return;
        }
    };
    let spec = arkts_lsp_test_support::completion_scale::ScaleSpec::boundary_files(layer);
    let corpus = arkts_lsp_test_support::completion_scale::ScaleCorpus::new(spec)
        .expect("the 10k spec is valid");
    let temp = tempfile::TempDir::new().expect("temporary project directory");
    let root = temp.path().to_path_buf();
    let corpus_summary = corpus.write(&root).expect("write the 10k corpus");
    println!(
        "scale corpus: files={} source_bytes={}",
        corpus_summary.files, corpus_summary.source_bytes
    );

    let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.preload_project();
    let snapshot = host.snapshot();

    // The cold build's wall time and the process's resident size are recorded
    // as **evidence**, never asserted: they are machine-dependent, and the
    // deterministic gates are the parity and checksum assertions below.
    let started = std::time::Instant::now();
    let cold = SurfaceIndex::build(&snapshot);
    let build_millis = started.elapsed().as_millis();
    let live = live_catalog(&snapshot);
    assert_eq!(
        summary(&modules_of(&cold.index)),
        summary(live.modules()),
        "a cold build indexes exactly the live catalog's modules"
    );

    let store = temp_store();
    let published = cold.index.publish(store.path()).expect("publish");
    let warm = SurfaceIndex::load(store.path(), cold.index.identity()).expect("load");
    assert_eq!(
        summary(&modules_of(&warm)),
        summary(live.modules()),
        "a warm load answers the same modules"
    );
    assert_eq!(
        warm.shard_checksums(),
        cold.index.shard_checksums(),
        "the published shards are the built ones"
    );

    // The retained bytes are a function of the published **rows** —
    // declarations, members and heritage edges — not of the corpus size in any
    // other way: the per-row figure is what a steady-state budget derives from.
    let stats = warm.stats();
    let rows = stats.declarations + stats.members + stats.heritage_edges;
    let per_row = stats.shard_bytes as f64 / rows.max(1) as f64;
    let rss = arkts_lsp_test_support::metrics::sample().rss_bytes;
    println!(
        "index report: files={} modules={} declarations={} edges={} members={} heritage={} shards={} \
         shard_bytes={} published_bytes={} mapped_bytes={} per_row={per_row:.1} \
         cold_build_ms={build_millis} rss_bytes={rss:?}",
        stats.files,
        stats.modules,
        stats.declarations,
        stats.edges,
        stats.members,
        stats.heritage_edges,
        stats.shards,
        stats.shard_bytes,
        published.bytes,
        warm.mapped_bytes(),
    );
    assert!(
        stats.shards <= arkts_lsp::index::shard::SHARD_BUCKETS,
        "the generation is bounded by its bucket count"
    );
    // Linearity is asserted on the **row** cost (declarations + members +
    // heritage edges), which is the quantity the index's bytes are a function
    // of: a per-declaration figure alone would move with how many members each
    // declaration happens to publish.
    assert!(
        per_row > 0.0 && per_row < 512.0,
        "a published row costs a bounded number of bytes: {per_row}"
    );
    assert!(
        stats.members > 0 && stats.heritage_edges > 0,
        "the scale corpus publishes members and heritage rows too: {stats:?}"
    );

    // The **prefix-index budget** on the same corpus: an empty prefix (every
    // name), a high-repeat prefix and a rare one, at cap 1 and 32. Whatever the
    // match count E, a page materialises at most cap + 1 rows and visits at
    // most cap + 1 entries — the acceptance's `materialized rows <= cap + 1`.
    let mut budget_report = Vec::new();
    for (prefix, cap) in [
        ("", 1usize),
        ("", 32),
        // The corpus's own high-repeat prefixes (`Zq*Bind`, `zq*Member`) and a
        // rare exact name.
        ("Zq", 1),
        ("Zq", 32),
        ("zq", 32),
        ("ZqHeadBind", 32),
    ] {
        warm.reset_query_stats();
        let page = warm.candidates(prefix, cap);
        let budget = warm.query_stats();
        assert!(
            budget.materialized_rows <= cap + 1,
            "scale prefix {prefix:?} cap {cap}: materialised {} > cap + 1",
            budget.materialized_rows
        );
        assert!(
            budget.visits <= cap + 1,
            "scale prefix {prefix:?} cap {cap}: visited {} > cap + 1",
            budget.visits
        );
        assert_eq!(budget.materialized_rows, page.rows.len());
        budget_report.push(format!(
            "prefix={prefix:?} cap={cap} rows={} truncated={} visits={} seeks={} comparisons={} clone_bytes={}",
            page.rows.len(),
            page.truncated,
            budget.visits,
            budget.cursor_seeks,
            budget.key_comparisons,
            budget.clone_bytes,
        ));
    }
    for line in &budget_report {
        println!("paging budget: {line}");
    }
    println!(
        "paging budget: resident_index_bytes={} rows={} bytes_per_indexed_row={:.2}",
        warm.query_index_bytes(),
        stats.declarations + stats.members + stats.heritage_edges,
        warm.query_index_bytes() as f64
            / (stats.declarations + stats.members + stats.heritage_edges).max(1) as f64,
    );
    assert!(published.bytes > 0);
}

// ---------------------------------------------------- review regressions

/// BLOCKER 1: an **unsaved overlay** edit must produce a new generation.
///
/// The live catalog reads the open document first, so an unsaved buffer that
/// adds an export publishes it; a rebuild that digests the *published* text
/// instead would call the file unchanged and keep answering the old surface.
#[test]
fn an_unsaved_overlay_edit_rebuilds_the_surface() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    let target = fixture.path("common/src/main/ets/unit_0_000.ets");
    let published = std::fs::read_to_string(&target).expect("read the target");
    let uri = arkts_lsp::text::path_to_uri(&target);
    let edited = format!("{published}\nexport const UnsavedOverlayExport = 1;\n");
    let mut host = fixture.host();
    host.open_document(arkts_lsp::text::Document::from_path(
        uri.clone(),
        &target,
        2,
        &edited,
    ));
    let snapshot = host.snapshot();

    let live = live_catalog(&snapshot);
    let live_names: BTreeSet<String> = live
        .modules()
        .iter()
        .flat_map(|module| module.exports.iter())
        .map(|export| export.exported_name.clone())
        .collect();
    assert!(
        live_names.contains("UnsavedOverlayExport"),
        "the live catalog publishes the overlay's export"
    );

    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.dirty_files >= 1,
        "the overlay moved the file's surface: {:?}",
        build.report
    );
    assert!(
        build.report.rebuilt_modules >= 1,
        "and the module was rebuilt: {:?}",
        build.report
    );
    let names: BTreeSet<String> = build
        .index
        .candidates("", usize::MAX)
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert!(
        names.contains("UnsavedOverlayExport"),
        "the rebuilt generation answers the overlay's export"
    );
    assert_eq!(
        summary(&modules_of(&build.index)),
        summary(live.modules()),
        "and agrees with the live catalog"
    );

    // Closing the overlay returns the generation to the published surface.
    let mut closed = fixture.host();
    closed.open_document(arkts_lsp::text::Document::from_path(
        uri.clone(),
        &target,
        2,
        &edited,
    ));
    assert!(closed.close(&uri));
    let after = SurfaceIndex::rebuild(&closed.snapshot(), Some(&build.index)).expect("rebuild");
    let after_names: BTreeSet<String> = after
        .index
        .candidates("", usize::MAX)
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert!(
        !after_names.contains("UnsavedOverlayExport"),
        "a discarded overlay does not leave its export behind"
    );
}

/// BLOCKER 2: publishing over a valid existing generation must leave it intact.
#[test]
fn publishing_over_a_valid_generation_leaves_it_loadable() {
    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();

    let first = index.publish(store.path()).expect("first publish");
    assert!(!first.already_present);
    assert!(first.directory.is_dir());

    let second = index.publish(store.path()).expect("second publish");
    assert!(second.already_present, "the generation is already there");
    assert!(
        second.directory.is_dir(),
        "and publishing over it must not remove it"
    );
    let loaded = SurfaceIndex::load(store.path(), index.identity())
        .expect("the generation is still loadable after a second publish");
    assert_eq!(summary(&modules_of(&loaded)), summary(&modules_of(&index)));
}

/// BLOCKER 3: a capped walk covers every match exactly, even when many distinct
/// declarations share one name.
#[test]
fn a_capped_walk_covers_every_match_when_names_repeat() {
    let fixture = Fixture::new();
    for module in 0..200 {
        fixture.write(
            &format!("common/src/main/ets/shared_{module}.ets"),
            &format!("export const SharedName = {module};\n"),
        );
    }
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let all = index.candidates("SharedName", usize::MAX);
    assert_eq!(
        all.rows.len(),
        200,
        "every module's distinct declaration is a candidate"
    );
    assert!(!all.truncated);

    let mut seen: Vec<arkts_lsp::index::persistent::CandidateKey> = Vec::new();
    let mut page = index.candidates("SharedName", 2);
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages <= 100, "the capped walk terminates");
        for row in &page.rows {
            assert!(
                !seen.contains(&row.key),
                "a page never repeats a candidate: {:?}",
                row.key
            );
            seen.push(row.key.clone());
        }
        assert_eq!(
            page.truncated,
            seen.len() < all.rows.len(),
            "truncated is true exactly while matches remain (page {pages})"
        );
        if !page.truncated {
            break;
        }
        let cursor = page.cursor.clone().expect("a truncated page has a cursor");
        page = index.candidates_after("SharedName", &cursor, 2);
    }
    assert_eq!(seen.len(), 200, "the walk reached every candidate");
    assert_eq!(pages, 100, "200 candidates in pages of 2");

    let exact = index.candidates("SharedName", 2);
    assert!(exact.truncated, "the exact prefix still has more matches");
    assert_eq!(exact.rows.len(), 2);
}

// ------------------------------------------------- members and heritage

/// The **live member surface** of the type a receiver expression names, read
/// through the projection the completion path itself calls
/// (`SdkSurface::project_expression`, reached from `features::completion`).
///
/// This is the oracle the member rows are compared against: the projection's
/// predicate decides what a container offers, and the index must publish the
/// same set — comparing against `type_body::outline_members` would be circular,
/// because that reader is narrower than the surface (it drops enum members,
/// nested types, object-literal methods and namespace members).
fn live_member_surface(
    snapshot: &AnalysisSnapshot,
    page_path: &Path,
    page_text: &str,
    receiver: &str,
) -> Vec<(String, arkts_lsp::syntax::ast::ItemKind)> {
    let graph = arkts_lsp::analysis::ModuleGraph::new(snapshot);
    let main = graph.load(page_path).expect("the page loads");
    let surface = arkts_lsp::analysis::sdk_surface::SdkSurface::new(snapshot, &graph);
    let tokens = arkts_lsp::syntax::lex(page_text).tokens;
    let start = page_text.find(receiver).expect("the receiver is present") as u32;
    let receiver_end = tokens
        .iter()
        .position(|token| u32::from(token.range.start()) == start)
        .expect("a token starts at the receiver");
    let projected = surface
        .project_expression(&main, page_text, &tokens, receiver_end)
        .expect("the receiver projects to its declared type");
    let mut members: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = projected
        .members
        .members
        .iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    members.sort();
    members
}

/// The live typed-view answer for one declaration's heritage: every published
/// `(relation tag, name, target)`, read from the declaration node the export
/// identity names.
fn live_heritage(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    owner_start: u32,
    owner_end: u32,
) -> Vec<(u8, String, String)> {
    use arkts_lsp::syntax::green::GreenElement;
    use arkts_lsp::syntax::tree::children_with_ranges;
    use arkts_lsp::syntax::typed_ast::declarations::{ContainerDecl, NodeRef};
    use arkts_lsp::text::TextPosition;

    let parsed = snapshot.parse_file(path).expect("the file parses");
    let decl = children_with_ranges(&parsed.output.green, TextPosition::new(0))
        .into_iter()
        .find_map(|(element, range)| {
            let GreenElement::Node(node) = element else {
                return None;
            };
            let decl = ContainerDecl::cast(NodeRef::new(&node, range.start()))?;
            let name = decl.name()?;
            (u32::from(name.range().start()) == owner_start
                && u32::from(name.range().end()) == owner_end)
                .then_some(decl)
        })
        .expect("the declaration is in the CST");
    let mut heritage: Vec<(u8, String, String)> = decl
        .heritage()
        .into_iter()
        .filter_map(|entry| {
            let name = entry.target_name();
            (!name.is_empty()).then(|| (entry.relation().tag(), name, entry.target_text()))
        })
        .collect();
    heritage.sort();
    heritage
}

/// The declaration identity of the exported name `name` in `path`.
fn owner_of(index: &SurfaceIndex, path: &Path, name: &str) -> (u32, u32) {
    let module = index.module(path).unwrap_or_else(|| {
        let targets = index
            .modules()
            .map(|module| module.target.display().to_string())
            .collect::<Vec<_>>();
        panic!(
            "the module {} is indexed; published targets: {targets:?}",
            path.display()
        )
    });
    let export = module
        .exports
        .iter()
        .find(|export| export.exported_name == name)
        .expect("the name is published");
    (
        u32::from(export.declaration.name_range.start()),
        u32::from(export.declaration.name_range.end()),
    )
}

#[test]
fn member_rows_match_the_live_member_surface() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/types.ets",
        "export enum Color { Red, Green }\n\
         export class Keeper { kept: number; keep() {} }\n\
         export namespace Ns { export const a = 1; export function f() {} }\n\
         export const literal = { make(): number { return 1; }, value: 2 };\n\
         export const annotated: Keeper = new Keeper();\n",
    );
    // The `@ohos.file.fs` shape this repository itself pins: a namespace whose
    // members come partly from its own body and partly from the `export { … }`
    // rows the projection synthesizes from the top-level declarations.
    fixture.write(
        "common/src/main/ets/fs.ets",
        "declare namespace fileIo {\n\
           export { open };\n\
           export { File };\n\
           namespace OpenMode { const READ_ONLY = 0; }\n\
         }\n\
         declare function open(path: string): Promise<File>;\n\
         declare interface File { fd: number; }\n\
         export default fileIo;\n",
    );
    // The page names each receiver, so the projection resolves it exactly as
    // completion does for a `Color.` request.
    let page = "import { Color, Keeper, Ns, literal, annotated } from '../../../../common/src/main/ets/types';\n\
                import fs from '../../../../common/src/main/ets/fs';\n\
                const a = Color.\nconst b = Keeper.\nconst c = Ns.\nconst d = literal.\n\
                const e = annotated.\nconst f = fs.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let types = fixture.path("common/src/main/ets/types.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    for (file, name, receiver) in [
        (&types, "Color", "Color."),
        (&types, "Keeper", "Keeper."),
        (&types, "Ns", "Ns."),
        (&types, "literal", "literal."),
        // An annotated variable: the projection resolves the annotation's type
        // and answers *its* members, so the rows must too.
        (&types, "annotated", "annotated."),
    ] {
        let (start, end) = owner_of(&index, file, name);
        let indexed: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
            .members_of(file, start, end)
            .into_iter()
            .map(|member| (member.name.clone(), member.kind))
            .collect();
        let live = live_member_surface(&snapshot, &page_path, page, receiver);
        assert!(
            !live.is_empty(),
            "{name} must offer members on the live surface (the oracle is real)"
        );
        assert_eq!(
            indexed, live,
            "{name}'s index rows must equal the live member surface"
        );
    }
}

#[test]
fn heritage_rows_match_the_live_clause_reader() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/types.ets",
        "export interface Base { id: number; }\n\
         export class Impl extends Base implements Serializable { label: string; }\n\
         export class Generic<T> extends Base<string> implements Comparable<T> { value: T; }\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let path = fixture.path("common/src/main/ets/types.ets");

    for name in ["Impl", "Generic", "Base"] {
        let (start, end) = owner_of(&index, &path, name);
        let indexed: Vec<(u8, String, String)> = index
            .heritage_of(&path, start, end)
            .into_iter()
            .map(|row| (row.relation.tag(), row.name.clone(), row.target.clone()))
            .collect();
        assert_eq!(
            indexed,
            live_heritage(&snapshot, &path, start, end),
            "{name}'s heritage rows must equal the live clause reader"
        );
    }

    let (start, end) = owner_of(&index, &path, "Generic");
    let heritage: Vec<(u8, String, String)> = index
        .heritage_of(&path, start, end)
        .into_iter()
        .map(|row| (row.relation.tag(), row.name.clone(), row.target.clone()))
        .collect();
    assert_eq!(
        heritage,
        vec![
            (1, "Base".to_owned(), "Base<string>".to_owned()),
            (2, "Comparable".to_owned(), "Comparable<T>".to_owned()),
        ],
        "extends comes before implements, with its arguments"
    );
}

#[test]
fn a_member_only_edit_invalidates_and_rebuilds() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/types.ets",
        "export class Only { first: number; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let path = fixture.path("common/src/main/ets/types.ets");
    let (start, end) = owner_of(&first, &path, "Only");
    assert_eq!(first.members_of(&path, start, end).len(), 1);

    // A member-only edit: the export name and kind are untouched.
    fixture.write(
        "common/src/main/ets/types.ets",
        "export class Only { first: number; second: string; }\n",
    );
    let build = SurfaceIndex::rebuild(&fixture.snapshot(), Some(&first)).expect("rebuild");
    assert!(
        build.report.dirty_files >= 1,
        "a member edit moves the file's surface: {:?}",
        build.report
    );
    let (start, end) = owner_of(&build.index, &path, "Only");
    let names: Vec<String> = build
        .index
        .members_of(&path, start, end)
        .into_iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        names.contains(&"second".to_owned()),
        "the new member is indexed: {names:?}"
    );
    assert_eq!(
        names,
        vec!["first".to_owned(), "second".to_owned()],
        "and both members are published"
    );
}

#[test]
fn a_capped_member_walk_covers_every_match() {
    let fixture = Fixture::new();
    for module in 0..200 {
        fixture.write(
            &format!("common/src/main/ets/owners_{module}.ets"),
            &format!("export class Owner{module} {{ SharedMember: number; }}\n"),
        );
    }
    let index = SurfaceIndex::build(&fixture.snapshot()).index;

    let all = index.members("SharedMember", usize::MAX);
    assert_eq!(all.rows.len(), 200, "every owner's member is a candidate");
    assert!(!all.truncated);

    let mut seen: Vec<arkts_lsp::index::persistent::MemberKey> = Vec::new();
    let mut page = index.members("SharedMember", 2);
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages <= 100, "the member walk terminates");
        for row in &page.rows {
            let key = arkts_lsp::index::persistent::MemberKey {
                owner_path: row.owner_path.clone(),
                owner_start: row.owner_start,
                owner_end: row.owner_end,
                name: row.name.clone(),
                kind: row.kind,
            };
            assert!(!seen.contains(&key), "no member is repeated");
            seen.push(key);
        }
        assert_eq!(
            page.truncated,
            seen.len() < all.rows.len(),
            "truncated is honest (page {pages})"
        );
        if !page.truncated {
            break;
        }
        let cursor = page.cursor.clone().expect("a truncated page has a cursor");
        page = index.members_after("SharedMember", &cursor, 2);
    }
    assert_eq!(seen.len(), 200, "the walk reached every member");
}

/// The semantics bump is **structural**: a generation whose name belongs to
/// another semantics version is not found, and a manifest payload that carries
/// another semantics version under this name is refused by identity.
#[test]
fn another_semantics_version_is_refused_exactly() {
    let fixture = Fixture::new();
    let index = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    let published = index.publish(store.path()).expect("publish");

    // A v1/v2 identity names a different directory: nothing to load there.
    for semantics in [1, 2] {
        let older = IndexIdentity {
            semantics,
            ..index.identity().clone()
        };
        assert_eq!(
            SurfaceIndex::load(store.path(), &older).err(),
            Some(IndexUnusable::Missing),
            "semantics {semantics} names no generation"
        );
    }

    // A manifest payload that claims another semantics version under **this**
    // generation's name is refused by identity, before any shard is trusted.
    let mut manifest = index_manifest(&index);
    manifest.identity.semantics = 2;
    std::fs::write(
        published.directory.join("manifest.bin"),
        arkts_lsp::index::shard::frame(&arkts_lsp::index::shard::encode_manifest(&manifest)),
    )
    .expect("write the hand-built manifest");
    assert_eq!(
        SurfaceIndex::load(store.path(), index.identity()).err(),
        Some(IndexUnusable::Identity {
            difference: "semantics"
        }),
        "the manifest's own semantics version is checked"
    );
}

/// The two branches a plain item walk cannot see: a namespace's `export { … }`
/// rows (how the SDK publishes `@ohos.file.fs`) and an annotated declaration
/// (whose members belong to the type the annotation names).
#[test]
fn the_annotated_variable_matches_the_live_surface() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/types.ets",
        "export class Keeper { kept: number; keep() {} }\n\
         export const annotated: Keeper = new Keeper();\n",
    );
    let page = "import { annotated } from '../../../../common/src/main/ets/types';\n\
                const e = annotated.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let types = fixture.path("common/src/main/ets/types.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    let (start, end) = owner_of(&index, &types, "annotated");
    let indexed: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&types, start, end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    let live = live_member_surface(&snapshot, &page_path, page, "annotated.");
    assert!(!live.is_empty(), "the oracle answers the annotated type");
    assert_eq!(
        indexed, live,
        "the annotated variable's rows equal the surface"
    );
}

/// The namespace `export { … }` branch: how the SDK publishes `@ohos.file.fs`.
#[test]
fn the_namespace_export_rows_match_the_live_surface() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/fs.ets",
        "declare namespace fileIo {\n\
           export { open };\n\
           export { File };\n\
           namespace OpenMode { const READ_ONLY = 0; }\n\
         }\n\
         declare function open(path: string): Promise<File>;\n\
         declare interface File { fd: number; }\n\
         export default fileIo;\n",
    );
    let page = "import fs from '../../../../common/src/main/ets/fs';\n\
                const f = fs.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let fs = fixture.path("common/src/main/ets/fs.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    let (start, end) = owner_of(&index, &fs, "default");
    let namespace: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&fs, start, end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    assert_eq!(
        namespace,
        live_member_surface(&snapshot, &page_path, page, "fs."),
        "the namespace's rows equal the live surface"
    );
    let names: Vec<String> = namespace.iter().map(|(name, _)| name.clone()).collect();
    assert_eq!(
        names,
        vec!["File".to_owned(), "OpenMode".to_owned(), "open".to_owned()],
        "including `open` and `File`, which the body alone does not name"
    );
}

/// The identity the export carries decides which declaration's surface is
/// published: a **nested** declaration that shares a name with a later
/// top-level one must not shadow it (a module-wide name search descends into
/// bodies and finds the nested one first).
#[test]
fn a_nested_shadowing_declaration_does_not_shadow_the_exported_one() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/shadow.ets",
        "declare namespace N { class C { nested: number; } }\n\
         export class C { top: number; }\n",
    );
    let page = "import { C } from '../../../../common/src/main/ets/shadow';\n\
                const x = C.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let path = fixture.path("common/src/main/ets/shadow.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    let (start, end) = owner_of(&index, &path, "C");
    let indexed: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&path, start, end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    let live = live_member_surface(&snapshot, &page_path, page, "C.");
    assert_eq!(
        live,
        vec![("top".to_owned(), arkts_lsp::syntax::ast::ItemKind::Field)]
    );
    assert_eq!(
        indexed, live,
        "the exported declaration's rows, not the nested namesake's"
    );
}

/// The projection's own member cap applies to the rows too, so a surface the
/// projection truncates is truncated identically in the index.
#[test]
fn the_member_cap_is_the_projections_own() {
    use arkts_lsp::analysis::sdk_surface::MAX_SURFACE_MEMBERS;
    let fixture = Fixture::new();
    let mut text = String::from("export class Wide {\n");
    for index in 0..MAX_SURFACE_MEMBERS + 8 {
        text.push_str(&format!("  field_{index}: number;\n"));
    }
    text.push_str("}\n");
    fixture.write("common/src/main/ets/wide.ets", &text);
    let page = "import { Wide } from '../../../../common/src/main/ets/wide';\n\
                const w = Wide.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let path = fixture.path("common/src/main/ets/wide.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    let (start, end) = owner_of(&index, &path, "Wide");
    let indexed: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&path, start, end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    let live = live_member_surface(&snapshot, &page_path, page, "Wide.");
    assert_eq!(
        indexed.len(),
        MAX_SURFACE_MEMBERS,
        "the projection's cap is the row cap"
    );
    assert_eq!(
        indexed, live,
        "and the capped rows equal the capped surface"
    );
}

// ------------------------------------------------ prefix-index query budget

/// The canonical candidate identity a test can compute **without** the index's
/// query path: the exported name and the declaration it resolves to. It is the
/// independent oracle the paged walk is checked against.
fn oracle_candidates(index: &SurfaceIndex, prefix: &str) -> BTreeSet<(String, PathBuf, u32, u32)> {
    index
        .modules()
        .flat_map(|module| {
            module
                .exports
                .iter()
                .filter(|export| export.exported_name.starts_with(prefix))
                .map(move |export| {
                    (
                        export.exported_name.clone(),
                        export.declaration.path.clone(),
                        u32::from(export.declaration.name_range.start()),
                        u32::from(export.declaration.name_range.end()),
                    )
                })
        })
        .collect()
}

/// The same oracle for members, keyed by name and owner identity.
fn oracle_members(index: &SurfaceIndex, prefix: &str) -> BTreeSet<(String, PathBuf, u32, u32)> {
    index
        .modules()
        .flat_map(|module| {
            module
                .members
                .iter()
                .filter(|member| member.name.starts_with(prefix))
                .map(move |member| {
                    (
                        member.name.clone(),
                        member.owner_path.clone(),
                        member.owner_start,
                        member.owner_end,
                    )
                })
        })
        .collect()
}

/// A corpus with one high-repeat prefix, one rare prefix and a Unicode name.
fn paging_fixture() -> Fixture {
    let fixture = Fixture::new();
    let mut text = String::new();
    for index in 0..600 {
        text.push_str(&format!("export const Capped{index:03} = {index};\n"));
    }
    text.push_str("export const RareNeedle = 1;\n");
    text.push_str("export const 变量名 = 2;\n");
    text.push_str("export const Ünicode = 3;\n");
    fixture.write("common/src/main/ets/paging.ets", &text);
    fixture
}

#[test]
fn a_prefix_page_materialises_at_most_the_cap_and_one() {
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let cold = SurfaceIndex::build(&snapshot).index;
    let store = temp_store();
    cold.publish(store.path()).expect("publish");
    let warm = SurfaceIndex::load(store.path(), cold.identity()).expect("load");

    for index in [&cold, &warm] {
        for (prefix, cap, expected_matches) in [
            ("Capped", 1usize, 600usize),
            ("Capped", 32, 600),
            ("", 1, 603),
            ("RareNeedle", 32, 1),
            ("Capped5", 32, 100),
            ("", 32, 603),
        ] {
            index.reset_query_stats();
            let page = index.candidates(prefix, cap);
            let stats = index.query_stats();
            assert_eq!(stats.queries, 1, "one query is one page");
            assert!(
                stats.materialized_rows <= cap + 1,
                "prefix {prefix:?} cap {cap}: materialised {} > cap + 1",
                stats.materialized_rows
            );
            assert!(
                stats.visits <= cap + 1,
                "prefix {prefix:?} cap {cap}: visited {} > cap + 1",
                stats.visits
            );
            assert_eq!(
                stats.materialized_rows,
                page.rows.len(),
                "the counter counts the rows the page answered with"
            );
            assert_eq!(
                page.truncated,
                expected_matches > cap,
                "truncated is the matches the cap dropped, for {prefix:?} cap {cap}"
            );
            if !page.truncated {
                assert_eq!(page.rows.len(), expected_matches.min(cap));
            }
            // The seek is logarithmic, not a scan: a 600-match prefix and a
            // 1-match prefix cost the same order of probes.
            assert!(
                stats.cursor_seeks <= 32,
                "the seek is a binary search: {} probes",
                stats.cursor_seeks
            );
        }

        // The page is exactly the canonical set's head: no row the oracle knows
        // is skipped, and nothing the oracle does not know is invented.
        index.reset_query_stats();
        let page = index.candidates("Capped5", 32);
        let oracle = oracle_candidates(index, "Capped5");
        assert_eq!(oracle.len(), 100);
        for row in &page.rows {
            assert!(
                oracle.contains(&(
                    row.name.clone(),
                    row.declaration.path.clone(),
                    u32::from(row.declaration.name_range.start()),
                    u32::from(row.declaration.name_range.end()),
                )),
                "every answered row is a real match: {}",
                row.name
            );
        }

        // A warm generation answers the same rows as the cold one.
        index.reset_query_stats();
        let warm_page = index.candidates("Capped", 4);
        assert_eq!(warm_page.rows.len(), 4);
        assert!(warm_page.truncated);
        assert!(index.query_stats().materialized_rows <= 5);
    }

    // The resident index is a fixed number of bytes per indexed row, reported.
    let bytes = cold.query_index_bytes();
    let entries = cold.stats().declarations + cold.stats().members + cold.stats().heritage_edges;
    assert!(bytes > 0, "the index occupies resident bytes");
    assert!(
        bytes <= entries * 32,
        "the budget is a few bytes per row: {bytes} bytes for {entries} rows"
    );
    println!("query index: entries={entries} resident_bytes={bytes}");
}

#[test]
fn the_paged_union_is_the_unpaged_canonical_order() {
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    for prefix in ["Capped", "Capped5", "", "RareNeedle", "变量"] {
        // The unpaged page is the canonical order.
        let canonical: Vec<(String, PathBuf, u32, u32)> = index
            .candidates(prefix, usize::MAX)
            .rows
            .into_iter()
            .map(|row| {
                (
                    row.name,
                    row.declaration.path,
                    u32::from(row.declaration.name_range.start()),
                    u32::from(row.declaration.name_range.end()),
                )
            })
            .collect();
        assert!(!canonical.is_empty() || prefix == "变量");

        for cap in [1usize, 32] {
            let mut walked: Vec<(String, PathBuf, u32, u32)> = Vec::new();
            let mut page = index.candidates(prefix, cap);
            let mut pages = 0;
            loop {
                pages += 1;
                assert!(pages < 1000, "the walk terminates for {prefix:?} cap {cap}");
                for row in &page.rows {
                    walked.push((
                        row.name.clone(),
                        row.declaration.path.clone(),
                        u32::from(row.declaration.name_range.start()),
                        u32::from(row.declaration.name_range.end()),
                    ));
                }
                if !page.truncated {
                    break;
                }
                let cursor = page.cursor.clone().expect("a truncated page has a cursor");
                page = index.candidates_after(prefix, &cursor, cap);
            }
            assert_eq!(
                walked, canonical,
                "the pages of {prefix:?} cap {cap} are the canonical order, exactly"
            );
            assert_eq!(
                pages,
                canonical.len().div_ceil(cap),
                "ceil(matches / cap) pages"
            );
        }
    }

    // Members page the same way, over the same kind of prefix index.
    for prefix in ["kept", ""] {
        let canonical: Vec<String> = index
            .members(prefix, usize::MAX)
            .rows
            .into_iter()
            .map(|row| row.name)
            .collect();
        for cap in [1usize, 32] {
            let mut walked: Vec<String> = Vec::new();
            let mut page = index.members(prefix, cap);
            loop {
                for row in &page.rows {
                    walked.push(row.name.clone());
                }
                if !page.truncated {
                    break;
                }
                let cursor = page.cursor.clone().expect("a truncated page has a cursor");
                page = index.members_after(prefix, &cursor, cap);
            }
            assert_eq!(walked, canonical, "member pages of {prefix:?} cap {cap}");
        }
        // The independent oracle agrees on the member set too.
        let oracle = oracle_members(&index, prefix);
        let walked: BTreeSet<(String, PathBuf, u32, u32)> = index
            .members(prefix, usize::MAX)
            .rows
            .into_iter()
            .map(|row| (row.name, row.owner_path, row.owner_start, row.owner_end))
            .collect();
        assert_eq!(walked, oracle, "members of {prefix:?} match the oracle");
    }
}

#[test]
fn cap_zero_answers_nothing_and_cannot_advance() {
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let page = index.candidates("Capped", 0);
    assert!(page.rows.is_empty(), "cap 0 answers no rows");
    assert!(page.truncated, "and says matches were left behind");
    assert!(
        page.cursor.is_none(),
        "an empty page has no cursor to advance"
    );

    let empty = index.candidates("NoSuchPrefixAnywhere", 0);
    assert!(empty.rows.is_empty());
    assert!(!empty.truncated, "no matches means nothing was truncated");

    let members = index.members("kept", 0);
    assert!(members.rows.is_empty());
    assert!(members.cursor.is_none());
}

#[test]
fn a_cursor_outside_the_page_range_still_seeks_correctly() {
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let first = index.candidates("Capped", 3);
    let head = first.cursor.clone().expect("a truncated page has a cursor");

    // A cursor at the page tail: the next page starts strictly after it, which
    // is exactly the canonical order's next three rows.
    let canonical: Vec<String> = index
        .candidates("Capped", usize::MAX)
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    let head_position = canonical
        .iter()
        .position(|name| *name == head.name)
        .expect("the cursor names a canonical row");
    let after_head = index.candidates_after("Capped", &head, 3);
    assert_eq!(
        after_head
            .rows
            .iter()
            .map(|row| row.name.clone())
            .collect::<Vec<_>>(),
        canonical[head_position + 1..head_position + 4].to_vec(),
        "the cursor is exclusive and continues the same order"
    );

    // A cursor *before* the range (a smaller name) must not skip the range's
    // head: the seek starts at the prefix's own lower bound.
    let before = arkts_lsp::index::persistent::CandidateKey {
        name: "Aaa".to_owned(),
        module: head.module.clone(),
        target: head.target.clone(),
        declaration_path: head.declaration_path.clone(),
        declaration_start: 0,
        declaration_end: 0,
    };
    let from_before = index.candidates_after("Capped", &before, 3);
    assert_eq!(
        from_before
            .rows
            .iter()
            .map(|row| row.name.clone())
            .collect::<Vec<_>>(),
        first
            .rows
            .iter()
            .map(|row| row.name.clone())
            .collect::<Vec<_>>(),
        "a cursor before the range answers the range's first page"
    );

    // A cursor *after* the range answers nothing.
    let past = arkts_lsp::index::persistent::CandidateKey {
        name: "Zzz".to_owned(),
        ..before.clone()
    };
    let from_past = index.candidates_after("Capped", &past, 3);
    assert!(from_past.rows.is_empty());
    assert!(!from_past.truncated);
}

#[test]
fn owner_lookup_visits_only_that_owners_rows() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/owners.ets",
        "export class One { a: number; b: number; }\n\
         export class Two { c: number; }\n",
    );
    // A second generation with many unrelated owners in front of the same one.
    let mut crowded = String::from("export class One { a: number; b: number; }\n");
    for index in 0..300 {
        crowded.push_str(&format!("export class Other{index:03} {{ x: number; }}\n"));
    }
    fixture.write("common/src/main/ets/crowded.ets", &crowded);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let small = fixture.path("common/src/main/ets/owners.ets");
    let large = fixture.path("common/src/main/ets/crowded.ets");
    let (start, end) = {
        let module = index.module(&small).expect("the module is indexed");
        let export = module
            .exports
            .iter()
            .find(|export| export.exported_name == "One")
            .expect("One is published");
        (
            u32::from(export.declaration.name_range.start()),
            u32::from(export.declaration.name_range.end()),
        )
    };

    index.reset_query_stats();
    let members = index.members_of(&small, start, end);
    let stats = index.query_stats();
    assert_eq!(members.len(), 2, "the owner's own members");
    assert_eq!(stats.visits, 2, "the lookup visits exactly those rows");
    assert_eq!(
        stats.materialized_rows, 0,
        "the rows are borrowed, not cloned"
    );
    assert!(stats.cursor_seeks <= 32, "the seek is logarithmic");

    // The same owner in a generation with 300 unrelated owners: the visits are
    // the same, because the index is keyed by the identity.
    let (large_start, large_end) = {
        let module = index.module(&large).expect("the module is indexed");
        let export = module
            .exports
            .iter()
            .find(|export| export.exported_name == "One")
            .expect("One is published");
        (
            u32::from(export.declaration.name_range.start()),
            u32::from(export.declaration.name_range.end()),
        )
    };
    index.reset_query_stats();
    let crowded_members = index.members_of(&large, large_start, large_end);
    assert_eq!(crowded_members.len(), 2);
    assert_eq!(
        index.query_stats().visits,
        2,
        "300 unrelated owners do not add a visit"
    );
}

#[test]
fn the_full_scan_negative_control_materialises_every_match() {
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    // The **negative control**: the shape this issue replaces — collect every
    // match into a keyed map, then truncate to the cap. It is re-implemented
    // here, in the test, so the comparison is deterministic and does not depend
    // on the production code still containing it.
    let mut collected: BTreeMap<(String, PathBuf, u32, u32), ()> = BTreeMap::new();
    for module in index.modules() {
        for export in &module.exports {
            if !export.exported_name.starts_with("Capped") {
                continue;
            }
            collected.insert(
                (
                    export.exported_name.clone(),
                    export.declaration.path.clone(),
                    u32::from(export.declaration.name_range.start()),
                    u32::from(export.declaration.name_range.end()),
                ),
                (),
            );
        }
    }
    let _page = collected.keys().take(1).cloned().collect::<Vec<_>>();
    let full_scan_rows = collected.len();
    assert_eq!(
        full_scan_rows, 600,
        "the negative control materialises all E"
    );

    // The index's own page for the same query materialises at most cap + 1.
    index.reset_query_stats();
    let page = index.candidates("Capped", 1);
    assert_eq!(page.rows.len(), 1);
    let stats = index.query_stats();
    assert!(stats.materialized_rows <= 2);
    assert!(
        stats.materialized_rows * 300 <= full_scan_rows,
        "the page costs a fraction of the full scan: {} vs {full_scan_rows}",
        stats.materialized_rows
    );
}

#[test]
fn a_unicode_prefix_pages_totally() {
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let exact = index.candidates("变量名", 8);
    assert_eq!(exact.rows.len(), 1, "a multi-byte prefix matches its name");
    assert_eq!(exact.rows[0].name, "变量名");
    assert!(!exact.truncated);

    let partial = index.candidates("变", 8);
    assert_eq!(partial.rows.len(), 1);
    assert_eq!(partial.rows[0].name, "变量名");

    // A multi-byte prefix is a range like any other: the pages union is the
    // unpaged order.
    let canonical: Vec<String> = index
        .candidates("", usize::MAX)
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect();
    let mut walked: Vec<String> = Vec::new();
    let mut page = index.candidates("", 7);
    loop {
        walked.extend(page.rows.iter().map(|row| row.name.clone()));
        if !page.truncated {
            break;
        }
        let cursor = page.cursor.clone().expect("cursor");
        page = index.candidates_after("", &cursor, 7);
    }
    assert_eq!(
        walked, canonical,
        "the empty prefix pages every name, in order"
    );
    assert!(canonical.contains(&"Ünicode".to_owned()));
}

#[test]
fn the_paging_benchmark_reports_its_raw_numbers() {
    if std::env::var("HAPX_INDEX_PAGING_BENCH").as_deref() != Ok("1") {
        arkts_lsp_test_support::optin::skip(
            "the paging microbenchmark is requested with HAPX_INDEX_PAGING_BENCH=1",
        );
        return;
    }
    let fixture = paging_fixture();
    let snapshot = fixture.snapshot();
    let started = std::time::Instant::now();
    let index = SurfaceIndex::build(&snapshot).index;
    let build_nanos = started.elapsed().as_nanos();
    println!(
        "bench: declarations={} members={} resident_bytes={} build_nanos={build_nanos}",
        index.stats().declarations,
        index.stats().members,
        index.query_index_bytes()
    );

    // The old shape's page cost, measured on the same corpus (the negative
    // control), and the new one's, in the same process.
    let old_started = std::time::Instant::now();
    let mut collected: BTreeMap<String, ()> = BTreeMap::new();
    for module in index.modules() {
        for export in &module.exports {
            if export.exported_name.starts_with("Capped") {
                collected.insert(export.exported_name.clone(), ());
            }
        }
    }
    let _ = collected.keys().take(1).count();
    let old_nanos = old_started.elapsed().as_nanos();

    index.reset_query_stats();
    let new_started = std::time::Instant::now();
    let page = index.candidates("Capped", 1);
    let new_nanos = new_started.elapsed().as_nanos();
    let stats = index.query_stats();
    println!(
        "bench: cap=1 old_full_scan_nanos={old_nanos} new_page_nanos={new_nanos} \
         materialized_rows={} visits={} cursor_seeks={} key_comparisons={} clone_bytes={} \
         rows={} truncated={}",
        stats.materialized_rows,
        stats.visits,
        stats.cursor_seeks,
        stats.key_comparisons,
        stats.clone_bytes,
        page.rows.len(),
        page.truncated,
    );
    assert!(stats.materialized_rows <= 2);
}

// ------------------------------------------------ forwarded and merged names

/// `export * as ns from './mod'` publishes the **forwarded module's** surface:
/// the row carries no declaration identity of its own, so it resolves through
/// the graph's export ladder — the same one the live member surface walks.
#[test]
fn a_star_namespace_export_publishes_the_forwarded_surface() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/mod.ets",
        "export class Thing { id: number; }\nexport const value = 1;\n",
    );
    fixture.write(
        "common/src/main/ets/barrel.ets",
        "export * as all from './mod';\n",
    );
    let page = "import { all } from '../../../../common/src/main/ets/barrel';\nconst x = all.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let barrel = fixture.path("common/src/main/ets/barrel.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    let (start, end) = owner_of(&index, &barrel, "all");
    let indexed: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&barrel, start, end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    let live = live_member_surface(&snapshot, &page_path, page, "all.");
    assert!(
        live.iter().any(|(name, _)| name == "Thing"),
        "the oracle answers the forwarded module's declarations: {live:?}"
    );
    assert_eq!(
        indexed, live,
        "the star-namespace row publishes the forwarded surface"
    );
    assert_eq!(
        index.stats().unresolved_member_owners,
        0,
        "a resolvable forwarded module is not a gap"
    );
}

/// A forwarded module that cannot be resolved is **recorded** (a stats gap),
/// not silently answered with an empty surface.
#[test]
fn an_unresolvable_star_export_is_recorded_rather_than_silently_empty() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/broken.ets",
        "export * as missing from './nope';\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let broken = fixture.path("common/src/main/ets/broken.ets");

    assert_eq!(
        index.stats().unresolved_member_owners,
        1,
        "the unresolved row is counted, not hidden: {:?}",
        index.stats()
    );
    let (start, end) = owner_of(&index, &broken, "missing");
    assert!(
        index.members_of(&broken, start, end).is_empty(),
        "and it answers no members"
    );
    // A generation with no such row reports no gap.
    let clean = Fixture::new();
    clean.write(
        "common/src/main/ets/ok.ets",
        "export class Fine { a: number; }\n",
    );
    assert_eq!(
        SurfaceIndex::build(&clean.snapshot())
            .index
            .stats()
            .unresolved_member_owners,
        0
    );
}

/// The **documented limit** for a name only an ambient declaration file
/// declares: such a file is not an indexed module, so it publishes no member
/// rows at all. No "merge the ambient declaration group" step runs: the
/// extraction has no such branch, because ambient areas
/// (`TopLevel`/`Component`/`Global`) and importable package areas
/// (`Api`/`Kits`) are disjoint and the catalog skips non-entry SDK declaration
/// files before module candidacy.
///
/// The fixture pins the limit so it is visible rather than hidden, and the
/// architecture note records it beside the row model. (A live-side comparison is
/// not asserted here: in a hermetic fixture the ambient file is neither an
/// indexed module nor reachable through the project graph, so a live call would
/// be asserting the fixture, not the contract.)
#[test]
fn an_ambient_only_declaration_publishes_no_rows_and_the_limit_is_pinned() {
    let ambient = "openharmony/ets/merged.d.ts";
    let source = "export declare function merged(x: number): void;\n\
                  export declare namespace merged { const v: number; }\n";
    let page_text = "const x = merged.\n";
    let materialized = SdkFixture::new()
        .sdk_file(ambient, source)
        .project_file("entry/src/main/ets/pages/Index.ets", page_text)
        .materialize()
        .expect("materialize the fixture");
    let project =
        Arc::new(ProjectModel::discover(&materialized.project_root).expect("discover the project"));
    let sdk = Arc::new(SdkModel::load(&FsLoaderIo, materialized.sdk_root.clone()));
    let mut host = AnalysisHost::new(project, sdk);
    host.preload_project();
    let snapshot = host.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    let ambient_path = materialized.sdk_path(ambient);
    assert!(
        snapshot.sdk.is_ambient_declaration(&ambient_path),
        "the fixture file is an ambient declaration"
    );
    assert!(
        index.module(&ambient_path).is_none(),
        "an ambient-only declaration file is not an indexed module"
    );
    assert!(
        index.modules().all(|module| module
            .members
            .iter()
            .all(|member| member.owner_path != ambient_path)),
        "and it publishes no member rows"
    );
    assert_eq!(
        index.stats().unresolved_member_owners,
        0,
        "the limit is not an unresolved export row"
    );
}

// ------------------------------------------- the canonical order, pinned

/// The canonical member order built **independently of the query path**: the
/// rows `modules()` holds, sorted by `(name, owner_path, owner_start,
/// owner_end, kind)`.
///
/// The tuple *is* the key, so the dedup the index's build performs (stable sort,
/// then the last of an equal run wins) collapses equal tuples to one — which is
/// what `Vec::dedup` does here, because equal keys carry identical payload.
fn canonical_members(
    index: &SurfaceIndex,
    prefix: &str,
) -> Vec<(String, PathBuf, u32, u32, arkts_lsp::syntax::ast::ItemKind)> {
    let mut rows: Vec<(String, PathBuf, u32, u32, arkts_lsp::syntax::ast::ItemKind)> = index
        .modules()
        .flat_map(|module| module.members.iter())
        .filter(|member| member.name.starts_with(prefix))
        .map(|member| {
            (
                member.name.clone(),
                member.owner_path.clone(),
                member.owner_start,
                member.owner_end,
                member.kind,
            )
        })
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

/// The canonical heritage order for one owner, built from the same rows: the
/// owner's relations in `(relation, name, target)` order.
fn canonical_heritage(
    index: &SurfaceIndex,
    owner_path: &Path,
    owner_start: u32,
    owner_end: u32,
) -> Vec<(u8, String, String)> {
    let mut rows: Vec<(u8, String, String)> = index
        .modules()
        .flat_map(|module| module.heritage.iter())
        .filter(|row| {
            row.owner_path == owner_path
                && row.owner_start == owner_start
                && row.owner_end == owner_end
        })
        .map(|row| (row.relation.tag(), row.name.clone(), row.target.clone()))
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

/// The member canonical order is **name-first** and is pinned by an expectation
/// built from `modules()`, not from the paged query: an owner-first comparator
/// (or any other order) must fail this test.
#[test]
fn the_member_canonical_order_is_name_first_and_independent_of_paging() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/alpha.ets",
        "export class Alpha { shared: number; onlyAlpha: number; }\n",
    );
    fixture.write(
        "common/src/main/ets/beta.ets",
        "export class Beta { shared: number; }\n",
    );
    fixture.write(
        "common/src/main/ets/gamma.ets",
        "export class Gamma { shared: number; 变量: number; }\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;

    for prefix in ["", "s", "shared", "only", "变量", "NoSuchMember"] {
        let expected = canonical_members(&index, prefix);
        let actual: Vec<(String, PathBuf, u32, u32, arkts_lsp::syntax::ast::ItemKind)> = index
            .members(prefix, usize::MAX)
            .rows
            .iter()
            .map(|member| {
                (
                    member.name.clone(),
                    member.owner_path.clone(),
                    member.owner_start,
                    member.owner_end,
                    member.kind,
                )
            })
            .collect();
        assert_eq!(
            actual, expected,
            "the canonical member order for {prefix:?} is the independent one"
        );
    }

    // The name leads: the whole enumeration is sorted by name first, so the
    // three owners' `shared` rows are adjacent and the multi-byte name sorts by
    // its own scalar value.
    let names: Vec<String> = index
        .members("", usize::MAX)
        .rows
        .iter()
        .map(|member| member.name.clone())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "the member enumeration is name-ordered");
    assert!(
        names
            .windows(2)
            .any(|pair| pair[0] == "shared" && pair[1] == "shared"),
        "same-named members of different owners are adjacent: {names:?}"
    );
    assert!(
        names.contains(&"变量".to_owned()),
        "UTF-8 names are enumerated"
    );

    // The heritage path is pinned the same way, by an independent expectation.
    let gamma = fixture.path("common/src/main/ets/gamma.ets");
    let (start, end) = {
        let module = index.module(&gamma).expect("the module is indexed");
        let export = module
            .exports
            .iter()
            .find(|export| export.exported_name == "Gamma")
            .expect("Gamma is published");
        (
            u32::from(export.declaration.name_range.start()),
            u32::from(export.declaration.name_range.end()),
        )
    };
    let expected = canonical_heritage(&index, &gamma, start, end);
    let actual: Vec<(u8, String, String)> = index
        .heritage_of(&gamma, start, end)
        .into_iter()
        .map(|row| (row.relation.tag(), row.name.clone(), row.target.clone()))
        .collect();
    assert_eq!(
        actual, expected,
        "the heritage order is the independent one"
    );
}

/// A shape whose heritage order differs from the source order: `implements Z, B`
/// must be published as `B` then `Z` (the relation, then the name), and the
/// expectation is again built from `modules()`.
#[test]
fn the_heritage_order_is_relation_then_name_independent_of_the_source_order() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/multi.ets",
        "export interface A { a: number; }\n\
         export interface Z { z: number; }\n\
         export interface B { b: number; }\n\
         export class Multi extends A implements Z, B { own: number; }\n",
    );
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let path = fixture.path("common/src/main/ets/multi.ets");
    let (start, end) = {
        let module = index.module(&path).expect("the module is indexed");
        let export = module
            .exports
            .iter()
            .find(|export| export.exported_name == "Multi")
            .expect("Multi is published");
        (
            u32::from(export.declaration.name_range.start()),
            u32::from(export.declaration.name_range.end()),
        )
    };
    let actual: Vec<(u8, String, String)> = index
        .heritage_of(&path, start, end)
        .into_iter()
        .map(|row| (row.relation.tag(), row.name.clone(), row.target.clone()))
        .collect();
    assert_eq!(
        actual,
        vec![
            (1, "A".to_owned(), "A".to_owned()),
            (2, "B".to_owned(), "B".to_owned()),
            (2, "Z".to_owned(), "Z".to_owned()),
        ],
        "extends first, then implements in name order"
    );
    assert_eq!(actual, canonical_heritage(&index, &path, start, end));
}

/// Two `export * as ns from '…'` rows in **one file** keep distinct owner
/// identities, so each alias publishes its own forwarded module's surface — not
/// the union of both.
#[test]
fn two_star_namespace_aliases_keep_distinct_owner_identities() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/one.ets",
        "export class One { oneMember: number; }\n",
    );
    fixture.write(
        "common/src/main/ets/two.ets",
        "export class Two { twoMember: number; }\n",
    );
    fixture.write(
        "common/src/main/ets/barrel.ets",
        "export * as one from './one';\nexport * as two from './two';\n",
    );
    let page = "import { one, two } from '../../../../common/src/main/ets/barrel';\n\
                const a = one.\nconst b = two.\n";
    fixture.write("feature1/src/main/ets/page.ets", page);
    let snapshot = fixture.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let barrel = fixture.path("common/src/main/ets/barrel.ets");
    let page_path = fixture.path("feature1/src/main/ets/page.ets");

    let (one_start, one_end) = owner_of(&index, &barrel, "one");
    let (two_start, two_end) = owner_of(&index, &barrel, "two");
    let one_rows: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&barrel, one_start, one_end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();
    let two_rows: Vec<(String, arkts_lsp::syntax::ast::ItemKind)> = index
        .members_of(&barrel, two_start, two_end)
        .into_iter()
        .map(|member| (member.name.clone(), member.kind))
        .collect();

    // The live surface is the oracle: each alias answers only its own module.
    assert_eq!(
        one_rows,
        live_member_surface(&snapshot, &page_path, page, "one."),
        "`one` publishes only the forwarded module `one`"
    );
    assert_eq!(
        two_rows,
        live_member_surface(&snapshot, &page_path, page, "two."),
        "`two` publishes only the forwarded module `two`"
    );
    assert!(
        one_rows.iter().any(|(name, _)| name == "One")
            && !one_rows.iter().any(|(name, _)| name == "Two"),
        "no union: {one_rows:?}"
    );
    assert!(
        two_rows.iter().any(|(name, _)| name == "Two")
            && !two_rows.iter().any(|(name, _)| name == "One"),
        "no union: {two_rows:?}"
    );
    assert_ne!(
        (one_start, one_end),
        (two_start, two_end),
        "each alias has its own owner identity"
    );
}

// ------------------------------------------- targeted assembly

/// Assert that a rebuild's generation is a full build's, value for value: the
/// same catalog modules, every module row (exports, members, heritage and the
/// consumed dependency record), the same coverage and the same shard bytes.
///
/// This is the "the optimization moves work, not answers" gate. It compares
/// against a **cold build of the same snapshot**, so a stale row, a stale
/// surface digest or a coverage field computed from the wrong rows all redden
/// it.
fn assert_generation_matches_a_full_build(build: &IndexBuild, snapshot: &AnalysisSnapshot) {
    let full = SurfaceIndex::build(snapshot);
    assert_eq!(
        modules_of(&build.index),
        modules_of(&full.index),
        "every catalog module is equal"
    );
    assert_eq!(
        build.index.coverage(),
        full.index.coverage(),
        "coverage is equal field for field"
    );
    assert_eq!(
        build.index.shard_checksums(),
        full.index.shard_checksums(),
        "the targeted generation holds exactly the full build's shard bytes"
    );
    assert_eq!(
        build.index.file_rows(),
        full.index.file_rows(),
        "every recorded file digest — including the assembled dependencies' — is the full build's"
    );
    for row in full.index.modules() {
        let targeted = build.index.module(&row.target).unwrap_or_else(|| {
            panic!(
                "{} is missing from the targeted build",
                row.target.display()
            )
        });
        assert_eq!(
            targeted,
            row,
            "{}'s row (exports, members, heritage, consumed) is equal",
            row.target.display()
        );
    }
    assert_eq!(
        build.index.stats().modules,
        full.index.stats().modules,
        "the same module count"
    );
    assert_eq!(
        build.index.stats().declarations,
        full.index.stats().declarations
    );
    assert_eq!(build.index.stats().members, full.index.stats().members);
    assert_eq!(
        build.index.stats().heritage_edges,
        full.index.stats().heritage_edges
    );
    assert_eq!(
        build.index.stats().reexport_cycles,
        full.index.stats().reexport_cycles,
        "the cycle diagnostic is exact when the previous generation had none"
    );
}

/// A dirty surface is assembled **only for the modules that consume it**, and
/// the generation is still the full build's answer.
#[test]
fn a_dirty_surface_assembles_only_its_consumers() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    // The last file of the feature chain: nothing imports it, so exactly one
    // module consumes the dirty surface.
    let target = fixture.path("feature1/src/main/ets/unit_1_002.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "feature1/src/main/ets/unit_1_002.ets",
        &format!("{original}\nexport const AssembledByTheTargetedPath = 1;\n"),
    );

    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(!build.report.cold);
    assert_eq!(build.report.dirty_files, 1, "one surface moved");
    assert_eq!(
        build.report.assembled,
        BTreeSet::from([target.clone()]),
        "only the module that consumed the dirty file was assembled: {:?}",
        build.report.assembled
    );
    assert_eq!(build.report.assembled_modules, 1);
    assert!(
        build.report.assembled_modules < first.module_count(),
        "the targeted path assembled fewer modules than the generation holds"
    );
    assert_eq!(build.report.full_fallback, None);
    assert!(
        build
            .index
            .candidates("AssembledByTheTargetedPath", 16)
            .rows[0]
            .name
            == "AssembledByTheTargetedPath",
        "the new declaration is discoverable"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A dirty file consumed by several modules assembles exactly those modules;
/// a module that merely imports the changed surface and publishes the same rows
/// does not spread the invalidation to its own consumers.
#[test]
fn a_dirty_file_consumed_by_several_modules_stops_where_the_rows_settle() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    let edited = fixture.path("common/src/main/ets/unit_0_000.ets");
    let original = std::fs::read_to_string(&edited).expect("read the edited file");
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        &format!("{original}\nexport const ConsumedBySeveral = 1;\n"),
    );
    // The direct consumers of `unit_0_000`: itself, the next file in the common
    // chain (which imports one of its classes for a call body), and the first
    // file of the feature module (which imports its base part/function).
    let expected = BTreeSet::from([
        edited.clone(),
        fixture.path("common/src/main/ets/unit_0_001.ets"),
        fixture.path("feature1/src/main/ets/unit_1_000.ets"),
    ]);

    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.assembled, expected,
        "the direct consumers were assembled and the frontier settled there"
    );
    assert_eq!(build.report.assembled_modules, expected.len());
    assert!(
        build.report.assembled_modules < first.module_count(),
        "the modules beyond the frontier were reused"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A **cross-module heritage edge** is a recorded assembly dependency: a dirty
/// base class reassembles its derived class even though the derived file did
/// not move, because the derived class's inherited members come from the base.
#[test]
fn a_cross_module_heritage_edge_reassembles_the_derived_module() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/base.ets",
        "export class Base { inherited: number = 1; }\n",
    );
    fixture.write(
        "feature1/src/main/ets/derived.ets",
        "import { Base } from '../../../../common/src/main/ets/base';\n\
         export class Derived extends Base { own: string = 'x'; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let base = fixture.path("common/src/main/ets/base.ets");
    let derived = fixture.path("feature1/src/main/ets/derived.ets");
    assert!(
        first
            .module(&derived)
            .expect("the derived module is indexed")
            .consumed
            .iter()
            .any(|(path, _)| path == &base),
        "the import edge is part of the derived module's dependency record"
    );

    // A member-only edit to the base: the derived file's text does not move,
    // but its inherited members do.
    fixture.write(
        "common/src/main/ets/base.ets",
        "export class Base { inherited: number = 1; added: string = 'y'; }\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.assembled.contains(&derived),
        "the derived module was reassembled through its recorded import edge: {:?}",
        build.report.assembled
    );
    assert_eq!(
        build.report.full_fallback, None,
        "the heritage edge is a recorded dependency, so targeting is provable"
    );
    let members: BTreeSet<String> = build
        .index
        .module(&derived)
        .expect("the derived module is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        members.contains("added"),
        "the derived module publishes the base's new inherited member: {members:?}"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A previous generation whose coverage carries an **unattributable traversal
/// hole** makes the targeted coverage unprovable, so the rebuild fails closed:
/// it assembles every module and says so, and the result is a full build's.
#[test]
fn an_unattributable_coverage_gap_falls_back_to_a_full_assembly() {
    let fixture = Fixture::new();
    // A re-export target that does not publish the name: the catalog records an
    // `UnresolvedExport` gap for the barrel's file.
    fixture.write(
        "common/src/main/ets/barrel.ets",
        "export { MissingFromTheLeaf } from './unit_0_000';\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    assert!(
        first
            .gap_report()
            .iter()
            .any(|gap| gap.starts_with("UnresolvedExport")),
        "the fixture carries an unresolved-export gap: {:?}",
        first.gap_report()
    );

    fixture.write(
        "feature1/src/main/ets/unit_1_002.ets",
        "export const AfterTheGap = 1;\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.full_fallback.is_some(),
        "the plan refused to target: {:?}",
        build.report
    );
    assert_eq!(
        build.report.assembled_modules,
        build.index.module_count(),
        "the fallback assembled every module"
    );
    assert_eq!(
        build.report.assembled.len(),
        build.index.module_count(),
        "and reported every target"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// The coverage comparison the split exists for: a targeted rebuild's coverage
/// (including a truncated module and its `ExportCapReached` hole) equals a cold
/// full build's, field for field.
#[test]
fn a_targeted_rebuilds_coverage_equals_a_full_builds() {
    let fixture = Fixture::new();
    // A module past the export cap: its `complete` flag and the coverage gap
    // survive a targeted rebuild of another file.
    let mut wide = String::new();
    for index in 0..4200 {
        wide.push_str(&format!("export const Wide{index} = {index};\n"));
    }
    fixture.write("common/src/main/ets/wide.ets", &wide);
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    assert!(!first.coverage().complete);
    assert!(
        first
            .gap_report()
            .iter()
            .any(|gap| gap.starts_with("ExportCapReached"))
    );

    fixture.write(
        "feature1/src/main/ets/unit_1_002.ets",
        "export const CoverageCompared = 1;\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.full_fallback, None,
        "an export-cap gap is recomputable from the row's complete flag"
    );
    assert_eq!(build.report.assembled_modules, 1);
    let coverage = build.index.coverage();
    assert_eq!(coverage.truncated_modules, 1, "the capped module survived");
    assert!(
        !coverage.complete,
        "an incomplete module keeps the generation incomplete"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// When every surface is dirty the targeted plan degenerates to a full
/// assembly — and still equals a cold build.
#[test]
fn an_all_dirty_batch_assembles_every_module_and_equals_a_full_build() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/unit_0_000.ets",
        "export const AllDirtySeed = 1;\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;

    let snapshot = fixture.snapshot();
    for (ordinal, path) in snapshot.known_paths().iter().enumerate() {
        if path.extension().and_then(|extension| extension.to_str()) != Some("ets") {
            continue;
        }
        let text = std::fs::read_to_string(path).expect("read the file");
        std::fs::write(
            path,
            format!("{text}\nexport const AllDirty{ordinal} = {ordinal};\n"),
        )
        .expect("write the file");
    }
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.assembled_modules,
        build.index.module_count(),
        "every module was assembled"
    );
    assert_eq!(build.report.dirty_files, build.report.assembled_modules);
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A cancelled targeted rebuild answers `Cancelled` and produces no generation
/// to publish: the store still holds the previous generation unchanged.
#[test]
fn a_cancelled_targeted_rebuild_produces_nothing_to_publish() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    first
        .publish(store.path())
        .expect("publish the first generation");

    fixture.write(
        "feature1/src/main/ets/unit_1_002.ets",
        "export const CancelledTargeted = 1;\n",
    );
    let cancel = CancelFlag::new();
    cancel.cancel();
    let outcome = SurfaceIndex::rebuild_with_cancel(&fixture.snapshot(), Some(&first), &cancel);
    assert_eq!(outcome.err(), Some(Cancelled));

    let loaded = SurfaceIndex::load(store.path(), first.identity())
        .expect("the previous generation is still loadable and unchanged");
    assert_eq!(summary(&modules_of(&loaded)), summary(&modules_of(&first)));
    assert_eq!(loaded.shard_checksums(), first.shard_checksums());
}

/// An older **semantics version** is refused by identity (not loaded, not
/// mistaken for corruption) and the exact-rebuild path that follows produces
/// the current generation.
///
/// The version field exists for exactly this transition: `consumed` now records
/// the resolved import targets, so a version-5 generation would under-invalidate
/// a targeted rebuild. The generation below is otherwise valid — loading it
/// under its own identity succeeds — which is what makes the refusal provably
/// about the version and nothing else.
#[test]
fn an_older_semantics_generation_is_refused_and_rebuilt_exactly() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let live = live_catalog(&snapshot);
    let current = SurfaceIndex::build(&snapshot).index;
    let store = temp_store();
    current.publish(store.path()).expect("publish");

    // Rewrite the published manifest as a version-5 one: same rows, same
    // shards, same coverage — one identity component older.
    let directory = current.directory(store.path());
    let manifest_path = directory.join("manifest.bin");
    let bytes = std::fs::read(&manifest_path).expect("read the manifest");
    let mut manifest =
        arkts_lsp::index::shard::decode_manifest(&bytes).expect("decode the manifest");
    manifest.identity.semantics -= 1;
    let framed =
        arkts_lsp::index::shard::frame(&arkts_lsp::index::shard::encode_manifest(&manifest));
    std::fs::write(&manifest_path, framed).expect("write the older manifest");

    // The same bytes, asked for as version 5, are a valid generation: the
    // refusal below cannot be a corruption finding.
    let mut older = current.identity().clone();
    older.semantics -= 1;
    let older_directory = store.path().join(older.generation_name());
    std::fs::create_dir_all(&older_directory).expect("create the older generation directory");
    for entry in std::fs::read_dir(&directory).expect("read the generation") {
        let entry = entry.expect("directory entry");
        std::fs::copy(entry.path(), older_directory.join(entry.file_name()))
            .expect("copy the generation file");
    }
    SurfaceIndex::load(store.path(), &older)
        .expect("the rewritten generation is valid for its own identity");

    // The current identity refuses it by the one component that moved.
    let refusal = SurfaceIndex::load(store.path(), current.identity())
        .expect_err("a version-5 generation is not the current one");
    assert_eq!(
        refusal,
        IndexUnusable::Identity {
            difference: "semantics"
        },
        "the refusal is the identity's semantics, never a corruption verdict"
    );

    // The caller's contract on any `IndexUnusable` is an exact rebuild; the
    // rebuild is the live catalog and publishes/loads as the current version.
    let rebuilt = SurfaceIndex::build(&snapshot);
    assert_eq!(
        summary(&modules_of(&rebuilt.index)),
        summary(live.modules())
    );
    rebuilt
        .index
        .publish(store.path())
        .expect("publish the rebuild");
    let loaded =
        SurfaceIndex::load(store.path(), rebuilt.index.identity()).expect("the rebuilt generation");
    assert_eq!(
        loaded.shard_checksums(),
        rebuilt.index.shard_checksums(),
        "the rebuild replaced the older generation exactly"
    );
    assert_eq!(summary(&modules_of(&loaded)), summary(live.modules()));
}

/// A generation that came back from the store (a warm start) rebuilds
/// targetedly: the plan reads the persisted rows and the recorded coverage
/// spellings, not in-process state.
#[test]
fn a_warm_loaded_generation_rebuilds_targetedly() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let store = temp_store();
    first.publish(store.path()).expect("publish");
    let loaded = SurfaceIndex::load(store.path(), first.identity()).expect("load");

    let target = fixture.path("feature1/src/main/ets/unit_1_002.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "feature1/src/main/ets/unit_1_002.ets",
        &format!("{original}\nexport const WarmedTarget = 1;\n"),
    );

    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&loaded)).expect("rebuild");
    assert_eq!(
        build.report.assembled,
        BTreeSet::from([target]),
        "a loaded generation's rows drove the same targeted plan"
    );
    assert_eq!(build.report.full_fallback, None);
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A four-hop heritage chain: dirtying only the base must reach **every**
/// derived class, because each hop's inherited members change its row and its
/// own-surface digest even though neither file's text nor `CatalogModule`
/// exports move.
///
/// This is the regression the exported-surface frontier missed: `leaf extends
/// mid extends m2 extends base` has no direct consumer edge from `base` to
/// `leaf`, so only an own-surface comparison can propagate the invalidation.
#[test]
fn a_multi_hop_heritage_chain_reassembles_every_derived_module() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/chain_base.ets",
        "export class ChainBase { base_member: number = 0; }\n",
    );
    fixture.write(
        "feature1/src/main/ets/chain_m1.ets",
        "import { ChainBase } from '../../../../common/src/main/ets/chain_base';\n\
         export class ChainM1 extends ChainBase { m1: number = 1; }\n",
    );
    fixture.write(
        "feature1/src/main/ets/chain_m2.ets",
        "import { ChainM1 } from './chain_m1';\n\
         export class ChainM2 extends ChainM1 { m2: number = 2; }\n",
    );
    fixture.write(
        "feature1/src/main/ets/chain_leaf.ets",
        "import { ChainM2 } from './chain_m2';\n\
         export class ChainLeaf extends ChainM2 { leaf: number = 3; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let base = fixture.path("common/src/main/ets/chain_base.ets");
    let m1 = fixture.path("feature1/src/main/ets/chain_m1.ets");
    let m2 = fixture.path("feature1/src/main/ets/chain_m2.ets");
    let leaf = fixture.path("feature1/src/main/ets/chain_leaf.ets");
    // The mid and leaf modules publish the base's member before the edit.
    for path in [&m1, &m2, &leaf] {
        assert!(
            first
                .module(path)
                .expect("the chain module is indexed")
                .members
                .iter()
                .any(|member| member.name == "base_member"),
            "{} inherits the base member before the edit",
            path.display()
        );
    }

    // Only the base gains a member: no other chain file's text moves.
    fixture.write(
        "common/src/main/ets/chain_base.ets",
        "export class ChainBase { base_member: number = 0; added: string = 'x'; }\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.assembled,
        BTreeSet::from([base.clone(), m1.clone(), m2.clone(), leaf.clone()]),
        "the frontier walked every hop to a fixed point: {:?}",
        build.report.assembled
    );
    assert_eq!(build.report.full_fallback, None);
    assert!(
        build.report.assembled_modules < first.module_count(),
        "the rest of the project was still reused"
    );
    for path in [&m1, &m2, &leaf] {
        let members: BTreeSet<String> = build
            .index
            .module(path)
            .expect("the chain module is indexed")
            .members
            .iter()
            .map(|member| member.name.clone())
            .collect();
        assert!(
            members.contains("added"),
            "{} publishes the base's new inherited member: {members:?}",
            path.display()
        );
    }
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A fresh assembly that **introduces** an unattributable traversal hole must
/// fail closed: the targeted coverage cannot subtract the hole the previous
/// generation did not have, so every module is assembled and the full coverage
/// is reported.
#[test]
fn a_fresh_unresolved_export_falls_back_to_a_full_assembly() {
    let fixture = Fixture::new();
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    assert!(
        first.gap_report().is_empty(),
        "the fixture starts without a traversal hole: {:?}",
        first.gap_report()
    );

    // The edit publishes a new name **and** adds an unresolved re-export: the
    // surface digest moves (so the module is assembled) and the assembly
    // produces a fresh `UnresolvedExport` gap.
    let target = fixture.path("feature1/src/main/ets/unit_1_002.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    fixture.write(
        "feature1/src/main/ets/unit_1_002.ets",
        &format!(
            "{original}\nexport const FreshlyAdded = 1;\n\
             export {{ MissingFromUnit }} from './unit_1_000';\n"
        ),
    );

    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.full_fallback.is_some(),
        "a fresh traversal hole makes the targeted coverage unprovable: {:?}",
        build.report
    );
    assert_eq!(
        build.report.assembled_modules,
        build.index.module_count(),
        "the fallback assembled every module"
    );
    assert!(
        build
            .index
            .gap_report()
            .iter()
            .any(|gap| gap.starts_with("UnresolvedExport")),
        "the hole is reported: {:?}",
        build.index.gap_report()
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// An import whose **name** does not resolve yet is still a dependency on the
/// file its specifier names.
///
/// `d.ets` writes `import { Base } from './late_base'` and `extends Base` while
/// `late_base.ets` publishes only `Other`. The binding resolves nothing, but the
/// file is what a later edit can turn into an inherited member; recording only
/// resolved bindings would drop the edge and leave `d` stale when `Base`
/// appears.
#[test]
fn an_import_that_gains_its_name_later_drags_the_importer() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/late_base.ets",
        "export class Other { other: number = 0; }\n",
    );
    fixture.write(
        "feature1/src/main/ets/late_derived.ets",
        "import { Base } from '../../../../common/src/main/ets/late_base';\n\
         export class LateDerived extends Base { d: number = 1; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let base = fixture.path("common/src/main/ets/late_base.ets");
    let derived = fixture.path("feature1/src/main/ets/late_derived.ets");
    let initial = first.module(&derived).expect("the importer is indexed");
    assert!(
        initial.consumed.iter().any(|(path, _)| path == &base),
        "the unresolved clause still records the file it imports: {:?}",
        initial.consumed
    );
    let initial_members: BTreeSet<String> = initial
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert_eq!(
        initial_members,
        BTreeSet::from(["d".to_owned()]),
        "the unresolved base contributes no inherited member yet"
    );

    // Only the imported file moves: `Base` appears with an inherited member.
    fixture.write(
        "common/src/main/ets/late_base.ets",
        "export class Other { other: number = 0; }\n\
         export class Base { inherited: number = 1; }\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.assembled,
        BTreeSet::from([base.clone(), derived.clone()]),
        "the previously unresolved import dragged its importer: {:?}",
        build.report.assembled
    );
    assert_eq!(build.report.full_fallback, None);
    let members: BTreeSet<String> = build
        .index
        .module(&derived)
        .expect("the importer is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        members.contains("inherited"),
        "the importer now resolves its base: {members:?}"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// The unresolved state is also a rename's intermediate state: the importer
/// names `Base2` while the exported class is still `Base`, then the export is
/// renamed. The edge recorded from the specifier is what reassembles the
/// importer when the name finally matches.
#[test]
fn a_rename_through_an_unresolved_import_reassembles_the_importer() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/rename_base.ets",
        "export class Base { inherited: number = 1; }\n",
    );
    fixture.write(
        "feature1/src/main/ets/rename_derived.ets",
        "import { Base2 } from '../../../../common/src/main/ets/rename_base';\n\
         export class RenameDerived extends Base2 { d: number = 1; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let base = fixture.path("common/src/main/ets/rename_base.ets");
    let derived = fixture.path("feature1/src/main/ets/rename_derived.ets");
    let initial = first.module(&derived).expect("the importer is indexed");
    assert!(
        initial.consumed.iter().any(|(path, _)| path == &base),
        "the unresolved rename target is still a recorded dependency"
    );
    assert!(
        !initial
            .members
            .iter()
            .any(|member| member.name == "inherited"),
        "the not-yet-renamed export contributes nothing"
    );

    fixture.write(
        "common/src/main/ets/rename_base.ets",
        "export class Base2 { inherited: number = 1; }\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.assembled,
        BTreeSet::from([base.clone(), derived.clone()]),
        "the renamed export reaches the importer that already spelled the new name: {:?}",
        build.report.assembled
    );
    let members: BTreeSet<String> = build
        .index
        .module(&derived)
        .expect("the importer is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        members.contains("inherited"),
        "the importer inherits through the renamed base: {members:?}"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// An import resolved **through a re-export barrel** depends on the barrel as
/// well as on the declaration it finally names: the barrel's surface decides
/// which declaration the clause binds, so a barrel edit must reach the
/// importer even when the declaration's file did not move.
#[test]
fn an_import_resolved_through_a_barrel_records_the_specifier_file() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/barrel_base.ets",
        "export class Base { inherited: number = 1; }\n",
    );
    fixture.write(
        "common/src/main/ets/barrel_other.ets",
        "export class OtherBase { other: number = 2; }\n",
    );
    fixture.write(
        "common/src/main/ets/barrel.ets",
        "export { Base } from './barrel_base';\n",
    );
    fixture.write(
        "feature1/src/main/ets/barrel_derived.ets",
        "import { Base } from '../../../../common/src/main/ets/barrel';\n\
         export class BarrelDerived extends Base { d: number = 1; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let barrel = fixture.path("common/src/main/ets/barrel.ets");
    let base = fixture.path("common/src/main/ets/barrel_base.ets");
    let derived = fixture.path("feature1/src/main/ets/barrel_derived.ets");
    let initial = first.module(&derived).expect("the importer is indexed");
    assert!(
        initial.consumed.iter().any(|(path, _)| path == &barrel)
            && initial.consumed.iter().any(|(path, _)| path == &base),
        "the specifier file and the resolved declaration are both dependencies: {:?}",
        initial.consumed
    );

    // The barrel now re-exports a different declaration under the same name.
    fixture.write(
        "common/src/main/ets/barrel.ets",
        "export { OtherBase as Base } from './barrel_other';\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.assembled.contains(&barrel) && build.report.assembled.contains(&derived),
        "the barrel edit reaches the importer that reads through it: {:?}",
        build.report.assembled
    );
    let members: BTreeSet<String> = build
        .index
        .module(&derived)
        .expect("the importer is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        members.contains("other"),
        "the importer now inherits the replacement declaration's member: {members:?}"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A **keyed re-export** hop is a dependency too: `export { X } from './y'` is
/// neither an import clause nor a fallthrough star, so its specifier target
/// must be recorded explicitly or an edit to the hop's own target leaves the
/// importers downstream stale.
#[test]
fn a_keyed_reexport_hop_is_a_recorded_dependency() {
    let fixture = Fixture::new();
    fixture.write(
        "common/src/main/ets/rev_ka.ets",
        "export class BaseA { a: number = 1; }\n",
    );
    fixture.write(
        "common/src/main/ets/rev_kb.ets",
        "export class BaseB { b: number = 2; }\n",
    );
    fixture.write(
        "common/src/main/ets/rev_k2.ets",
        "export { BaseA as Base } from './rev_ka';\n",
    );
    fixture.write(
        "common/src/main/ets/k1.ets",
        "export { Base } from './rev_k2';\n",
    );
    fixture.write(
        "feature1/src/main/ets/keyed_derived.ets",
        "import { Base } from '../../../../common/src/main/ets/k1';\n\
         export class KeyedDerived extends Base { d: number = 3; }\n",
    );
    let first = SurfaceIndex::build(&fixture.snapshot()).index;
    let k2 = fixture.path("common/src/main/ets/rev_k2.ets");
    let k1 = fixture.path("common/src/main/ets/k1.ets");
    let derived = fixture.path("feature1/src/main/ets/keyed_derived.ets");
    let k1_row = first.module(&k1).expect("the barrel is indexed");
    assert!(
        k1_row.consumed.iter().any(|(path, _)| path == &k2),
        "the keyed re-export's specifier target is in the barrel's dependency record: {:?}",
        k1_row.consumed
    );
    let before: BTreeSet<String> = first
        .module(&derived)
        .expect("the importer is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        before.contains("a"),
        "the importer inherits BaseA: {before:?}"
    );

    // Only the intermediate keyed hop changes: its target becomes BaseB.
    fixture.write(
        "common/src/main/ets/rev_k2.ets",
        "export { BaseB as Base } from './rev_kb';\n",
    );
    let snapshot = fixture.snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.assembled.contains(&k2)
            && build.report.assembled.contains(&k1)
            && build.report.assembled.contains(&derived),
        "the hop edit walked to the barrel and its importer: {:?}",
        build.report.assembled
    );
    let members: BTreeSet<String> = build
        .index
        .module(&derived)
        .expect("the importer is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        members.contains("b") && !members.contains("a"),
        "the importer inherits the replacement target: {members:?}"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);
}

/// A dirty **SDK/ambient declaration** cannot be attributed to consumers: an
/// ambient name resolves without an import edge, so any module may depend on
/// it. A mixed batch (ambient + ordinary file) must therefore fail closed
/// instead of assembling only the ordinary file's consumers.
#[test]
fn an_ambient_and_an_ordinary_dirty_input_fail_closed() {
    let materialized = SdkFixture::new()
        .sdk_file(
            "openharmony/ets/component/ambient.d.ts",
            "declare class AmbientBase { inherited: number; }\n",
        )
        .sdk_file(
            "openharmony/ets/kits/@kit.AmbientKit.d.ts",
            "export * from '../component/ambient';\n",
        )
        .project_file(
            "entry/src/main/ets/pages/Index.ets",
            "export class Derived extends AmbientBase { d: number = 1; }\n",
        )
        .project_file(
            "entry/src/main/ets/pages/other.ets",
            "export const Other = 1;\n",
        )
        .materialize()
        .expect("materialize the fixture");
    let ambient_rel = "openharmony/ets/component/ambient.d.ts";
    let host = || {
        let project = Arc::new(
            ProjectModel::discover(&materialized.project_root).expect("discover the project"),
        );
        let sdk = Arc::new(SdkModel::load(&FsLoaderIo, materialized.sdk_root.clone()));
        let mut host = AnalysisHost::new(project, sdk);
        host.preload_project();
        host
    };
    let first = SurfaceIndex::build(&host().snapshot()).index;
    let derived = materialized
        .project_root
        .join("entry/src/main/ets/pages/Index.ets");
    let ambient = materialized.sdk_path(ambient_rel);
    let before: BTreeSet<String> = first
        .module(&derived)
        .expect("the ambient-dependent module is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        before.contains("inherited"),
        "the ambient base contributes a member before the edit: {before:?}"
    );

    // The ambient declaration gains a member; an ordinary file changes too, so
    // the dirty set is mixed.
    std::fs::write(
        &ambient,
        "declare class AmbientBase { inherited: number; added: string; }\n",
    )
    .expect("rewrite the ambient declaration");
    std::fs::write(
        materialized
            .project_root
            .join("entry/src/main/ets/pages/other.ets"),
        "export const Other = 2;\n",
    )
    .expect("rewrite the ordinary file");

    let snapshot = host().snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert!(
        build.report.full_fallback.is_some(),
        "an ambient dirty input cannot be attributed: {:?}",
        build.report
    );
    assert_eq!(
        build.report.assembled_modules,
        build.index.module_count(),
        "the fallback assembled every module"
    );
    let members: BTreeSet<String> = build
        .index
        .module(&derived)
        .expect("the ambient-dependent module is indexed")
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect();
    assert!(
        members.contains("added"),
        "the rebuilt generation carries the ambient member: {members:?}"
    );
    assert_generation_matches_a_full_build(&build, &snapshot);

    // The read-but-unconsumed ambient file now has a digest baseline, so an
    // unchanged generation is a no-op: the fail-closed guard must not fire on
    // "the previous generation did not consume it".
    let mut current = build.index;
    let expected_shards = current.shard_checksums();
    for round in 1..=2 {
        let snapshot = host().snapshot();
        let again = SurfaceIndex::rebuild(&snapshot, Some(&current)).expect("rebuild");
        assert_eq!(
            again.report.dirty_files, 0,
            "round {round}: no content digest moved"
        );
        assert_eq!(
            again.report.assembled_modules, 0,
            "round {round}: nothing was assembled"
        );
        assert_eq!(
            again.report.full_fallback, None,
            "round {round}: an unchanged ambient baseline must not fail closed"
        );
        assert_eq!(
            again.index.shard_checksums(),
            expected_shards,
            "round {round}: the generation is byte-identical"
        );
        current = again.index;
    }
}
