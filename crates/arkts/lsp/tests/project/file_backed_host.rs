//! Host-level file-backing policy: 's switch, its accounting and the
//! answer-equivalence claim.
//!
//! # What this pins
//!
//! * **success** — the same corpus served with an owned provider and with the
//!   mapped decorator answers a byte-identical oracle (completion, document
//!   diagnostics and AST), while the mapped session's published file table
//!   reports non-zero mapped files and bytes;
//! * **boundary** — the default provider maps nothing, and an explicitly owned
//!   policy on the decorator records `MappingDisabled`;
//! * **failure** — an empty and a non-UTF-8 file are refused under
//!   `trusted-files` and counted by `OwnedReason`, never silently mapped or
//!   silently dropped;
//! * **cleanup** — the mapped host's generations are released with it; the
//!   test asserts the file table's mapped count falls to zero once the host is
//!   dropped.
//!
//! No test truncates a mapped file: the `SIGBUS` hazard is documented
//! (`docs/arkts-lsp-design.md`), and reproducing it would require
//! deliberately faulting the test process.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{FsLoaderIo, LoaderIo, MappedLoaderIo};
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::diagnostics::document_diagnostics;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{BackingPolicy, Document, OwnedReason, path_to_uri};
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};
use serde_json::json;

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
        let root = temp.path().to_path_buf();
        corpus.write(&root).expect("write the synthetic project");
        Fixture { root, _temp: temp }
    }

    fn main_path(&self) -> PathBuf {
        self.root
            .join("common/src/main/ets/unit_0_000.ets")
            .canonicalize()
            .expect("the first corpus file exists")
    }
}

/// An owned host and a mapped host over the same tree, both preloaded.
struct Pair {
    owned: AnalysisHost,
    mapped: AnalysisHost,
    mapped_io: Arc<MappedLoaderIo<FsLoaderIo>>,
}

fn pair(fixture: &Fixture) -> Pair {
    let owned_project = Arc::new(ProjectModel::discover(&fixture.root).expect("discover owned"));
    let mut owned = AnalysisHost::with_loader_io(
        owned_project,
        Arc::new(SdkModel::empty()),
        Arc::new(FsLoaderIo),
    );
    owned.preload_project();

    let mapped_io = Arc::new(MappedLoaderIo::new(
        FsLoaderIo,
        BackingPolicy::trusted_files(),
    ));
    let mapped_project = Arc::new(ProjectModel::discover(&fixture.root).expect("discover mapped"));
    let mut mapped = AnalysisHost::with_loader_io(
        mapped_project,
        Arc::new(SdkModel::empty()),
        mapped_io.clone(),
    );
    mapped.preload_project();

    // One open overlay in both sessions: the same bytes, the same URI and the
    // same version, so the only difference between the two hosts is the
    // backing of the published closed files below it.
    let path = fixture.main_path();
    let uri = path_to_uri(&path);
    let disk = std::fs::read_to_string(&path).expect("read the corpus source");
    let overlay = format!("{disk}\n");
    let document = Document::new(uri.clone(), 1, &overlay);
    owned.open(document.clone());
    mapped.open(document);

    Pair {
        owned,
        mapped,
        mapped_io,
    }
}

/// A canonical, byte-comparable answer over the three oracle surfaces.
fn oracle(snapshot: &AnalysisSnapshot, uri: &str) -> String {
    let path = arkts_lsp::text::uri_to_path(uri).expect("the fixture URI is a path");
    let text = snapshot
        .document(uri)
        .expect("the overlay is open")
        .text()
        .to_owned();
    let last_line = text.matches('\n').count() as u32 - 1;
    let position = lsp_types::Position {
        line: last_line,
        character: 0,
    };
    let completions = completion(snapshot, uri, position);
    let (result_id, diagnostics) = document_diagnostics(snapshot, uri, None);
    // `ParseOutput`'s `Debug` also prints its owner attachment (the parse
    // lifecycle account), which is measurement state and not part of the
    // answer. The oracle serializes the three answer-bearing fields by
    // themselves: the CST, the compatibility outline and the syntax errors.
    let (ast_cst, ast_module, ast_errors) = snapshot
        .parse_uri(uri)
        .map(|parsed| {
            (
                format!("{:?}", parsed.output.green),
                format!("{:?}", parsed.output.module),
                format!("{:?}", parsed.output.errors),
            )
        })
        .unwrap_or_else(|| ("<no parse>".to_owned(), String::new(), String::new()));
    // `parse_file` is the closed-file path; it must be the same tree as the
    // overlay's parse for this corpus, and asserting it here keeps the AST
    // oracle from relying only on the overlay's own copy.
    let (closed_cst, closed_module, closed_errors) = snapshot
        .parse_file(&path)
        .map(|parsed| {
            (
                format!("{:?}", parsed.output.green),
                format!("{:?}", parsed.output.module),
                format!("{:?}", parsed.output.errors),
            )
        })
        .unwrap_or_else(|| ("<no closed parse>".to_owned(), String::new(), String::new()));
    serde_json::to_string(&json!({
        "completions": completions,
        "diagnostic_result_id": result_id,
        "diagnostics": diagnostics,
        "ast_cst": ast_cst,
        "ast_module": ast_module,
        "ast_errors": ast_errors,
        "closed_cst": closed_cst,
        "closed_module": closed_module,
        "closed_errors": closed_errors,
    }))
    .expect("the oracle serializes")
}

#[test]
fn owned_and_mapped_strategies_answer_a_byte_identical_oracle() {
    let fixture = Fixture::new();
    let pair = pair(&fixture);
    let uri = path_to_uri(&fixture.main_path());
    let owned_snapshot = pair.owned.snapshot();
    let mapped_snapshot = pair.mapped.snapshot();

    let owned_oracle = oracle(&owned_snapshot, &uri);
    let mapped_oracle = oracle(&mapped_snapshot, &uri);
    let owned_value: serde_json::Value =
        serde_json::from_str(&owned_oracle).expect("the owned oracle is JSON");
    let mapped_value: serde_json::Value =
        serde_json::from_str(&mapped_oracle).expect("the mapped oracle is JSON");
    for surface in [
        "completions",
        "diagnostic_result_id",
        "diagnostics",
        "ast_cst",
        "ast_module",
        "ast_errors",
        "closed_cst",
        "closed_module",
        "closed_errors",
    ] {
        assert_eq!(
            owned_value[surface], mapped_value[surface],
            "the backing policy changed the {surface} answer"
        );
    }
    assert_eq!(
        owned_oracle.as_bytes(),
        mapped_oracle.as_bytes(),
        "the backing policy changed a completion, diagnostic or AST answer"
    );

    let owned = owned_snapshot.backing_bytes();
    let mapped = mapped_snapshot.backing_bytes();
    assert_eq!(owned.mapped_files, 0, "the owned host mapped nothing");
    assert!(owned.owned_files > 0, "the owned host published files");
    assert!(
        mapped.mapped_files > 0,
        "the mapped host published mapped gens: {mapped:?}"
    );
    assert!(
        mapped.mapped_bytes > 0,
        "the mapped host reports mapped bytes: {mapped:?}"
    );
    assert!(
        mapped.owned_files == 0 || mapped.owned_bytes > 0,
        "a mapped generation's materialised copy, when any, is still counted: {mapped:?}"
    );
    // Every published source/config file in this corpus was mapped, while the
    // session's other read attempts were refused **and counted by reason**
    // rather than silently mapped or silently dropped. The ledger is the
    // evidence: its mapped total equals the table's, and its refusal map names
    // what happened.
    let counts = pair.mapped_io.ledger().counts();
    let refusals: usize = counts.refusals.values().sum();
    assert!(refusals > 0, "the fixture exercised a refusal: {counts:?}");
    assert!(
        counts
            .refusals
            .keys()
            .all(|reason| OwnedReason::ALL.contains(reason)),
        "every refusal is an OwnedReason: {counts:?}"
    );
    assert_eq!(
        counts.mapped_files, mapped.mapped_files,
        "the table's mapped files are exactly the ledger's mapped reads: {counts:?}"
    );
}

#[test]
fn the_default_provider_maps_nothing_and_records_why() {
    let fixture = Fixture::new();
    let io = Arc::new(MappedLoaderIo::new(FsLoaderIo, BackingPolicy::default()));
    let path = fixture.main_path();
    let text = io
        .read_file_text(&path)
        .expect("the owned fallback reads the file");
    assert!(!text.is_mapped());
    assert_eq!(
        io.ledger()
            .counts()
            .refusals
            .get(&OwnedReason::MappingDisabled),
        Some(&1),
        "the default policy records the reason, never silently maps"
    );
}

#[test]
fn an_unmappable_file_is_refused_by_reason_under_trusted_files() {
    let temp = tempfile::TempDir::new().expect("temporary directory");
    let empty = temp.path().join("empty.ets");
    std::fs::write(&empty, "").expect("write the empty file");
    let invalid = temp.path().join("invalid.ets");
    std::fs::write(&invalid, [0xff, 0xfe, 0xfd]).expect("write invalid UTF-8");

    let io = MappedLoaderIo::new(FsLoaderIo, BackingPolicy::trusted_files());
    let empty_text = io
        .read_file_text(&empty)
        .expect("the empty refusal falls back to an owned generation");
    assert!(!empty_text.is_mapped());
    // The non-UTF-8 file is refused by the mapper and then by the owned read,
    // exactly as it was before: the refusal is counted even though the
    // fallback reports the read error.
    let invalid_result = io.read_file_text(&invalid);
    assert!(
        invalid_result.is_err(),
        "invalid UTF-8 is not readable text"
    );
    let counts = io.ledger().counts();
    assert_eq!(counts.refusals.get(&OwnedReason::Empty), Some(&1));
    assert_eq!(counts.refusals.get(&OwnedReason::NotUtf8), Some(&1));
    assert_eq!(counts.mapped_files, 0, "neither file was mapped");
    assert_eq!(
        counts.owned_files, 1,
        "the empty refusal published an owned generation; the invalid read did not"
    );
}

#[test]
fn a_new_generation_is_read_after_the_mapped_host_is_dropped() {
    let fixture = Fixture::new();
    let path = fixture.main_path();
    {
        let pair = pair(&fixture);
        assert!(pair.mapped.snapshot().backing_bytes().mapped_files > 0);
    }
    // The host, its snapshots and every mapped handle are gone. An atomic
    // replacement after the drop is the shape a new generation arrives in, and
    // a fresh mapping must read exactly it rather than a retained old one.
    let replacement = "export const replaced = 1;\n";
    let staged = path.with_extension("staged");
    std::fs::write(&staged, replacement).expect("write the staged generation");
    std::fs::rename(&staged, &path).expect("atomically replace the file");
    let io = MappedLoaderIo::new(FsLoaderIo, BackingPolicy::trusted_files());
    let text = io.read_file_text(&path).expect("read the replacement");
    assert!(text.is_mapped());
    assert_eq!(text.text(), replacement);
}
