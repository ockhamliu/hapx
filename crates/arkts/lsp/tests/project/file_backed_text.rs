//! File-backed (mapped) closed-file text.
//!
//! # What this pins
//!
//!  asks for a *safe* file-backed generation behind the shared
//! [`FileText`] landed, for the measured choice between mapping and the
//! owned fallback, and for the exact-cache and lifecycle evidence that choice
//! needs. The batches below are the contract's own:
//!
//! * **success** — a mapped closed file answers its exact bytes and its exact
//!   UTF-16 positions, the production loader seam publishes mapped generations,
//!   the parser reads them without a copy, and an open/edit/save/close/reopen
//!   sequence keeps every generation exact;
//! * **boundary** — the empty file, the byte limit, Unicode/UTF-16, and cache
//!   budgets (`0`, too small, default) that change only recomputation;
//! * **failure** — atomic replacement, deletion, in-place truncation, an
//!   unreadable file and a non-UTF-8 file, all without `SIGBUS` or a dangling
//!   reference;
//! * **cleanup** — the last reference releases the mapping, eviction and a
//!   dropped decorator release theirs, and a failed read retains nothing;
//! * **report** — the four §9.1 memory categories plus the process page-fault
//!   line, each with its own availability, and an opt-in 10k-scale owned vs
//!   mapped comparison.
//!
//! Nothing here is a wall-time promise. The deterministic gates are counts and
//! weak references; RSS is reported as an aid and never asserted on.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{
    FsLoaderIo, GenerationCache, InputTransaction, InputView, Inputs, LayeredView, LoaderIo,
    MappedLoaderIo, SeamMemo, open_mapped_generation,
};
#[cfg(unix)]
use arkts_lsp::base_db::{generation_is_safe_to_read, generation_still_matches};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{
    BackingDecision, BackingPolicy, FileText, MappedFile, MappingMode, OwnedReason, TextBacking,
    TextPosition, memory_readings,
};
use arkts_lsp_test_support::completion_scale::{ScaleCorpus, ScaleSpec};
use arkts_lsp_test_support::optin;
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};

// ---------------------------------------------------------------- fixtures

/// A temporary tree plus the file written into it.
struct Generation {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Generation {
    fn new(name: &str, text: &str) -> Generation {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let path = dir.path().join(name);
        std::fs::write(&path, text).expect("write the generation");
        Generation { _dir: dir, path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Replace the generation atomically: a complete write to a sibling, then a
    /// rename over the path. This is the shape architecture §9.1 requires a new
    /// generation to arrive in.
    fn replace_atomically(&self, text: &str) {
        let staged = self.path.with_extension("staged");
        std::fs::write(&staged, text).expect("write the staged generation");
        std::fs::rename(&staged, &self.path).expect("atomically replace the generation");
    }

    /// Truncate the file **in place** — the fault hazard a mapping cannot
    /// survive, and therefore the case the seam must refuse rather than read
    /// (an in-place *rewrite* is the other hazard, and it fails as invalid text
    /// rather than as a fault).
    #[cfg(unix)]
    fn truncate_in_place(&self, len: u64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&self.path)
            .expect("open for truncation");
        file.set_len(len).expect("shorten the file");
        file.sync_all().expect("flush the truncation");
    }
}

/// A provider that maps whatever the policy allows, over the real filesystem,
/// through the **production** mapper (`arkts-mmap-text`, reached by the loader
/// seam's `open_mapped_generation`).
fn mapping_io(policy: BackingPolicy) -> MappedLoaderIo<FsLoaderIo> {
    MappedLoaderIo::new(FsLoaderIo, policy)
}

/// [`mapping_io`] with a byte budget for retained generations.
fn mapping_io_with_cache(policy: BackingPolicy, budget: u64) -> MappedLoaderIo<FsLoaderIo> {
    MappedLoaderIo::with_cache(FsLoaderIo, policy, budget)
}

/// The generation a seam read produces for `path`.
fn seam_generation(io: &dyn LoaderIo, path: &Path) -> FileText {
    SeamMemo::new()
        .read_file_text(io, path)
        .expect("the seam reads the file")
}

/// The UTF-16 position of every byte offset in `text`, through `text`'s own
/// line index. This is the coordinate surface the contract requires to be
/// exact, and it is compared across backings byte for byte.
fn positions(text: &FileText) -> Vec<lsp_types::Position> {
    let index = text.line_index();
    (0..=text.len())
        .map(|offset| index.position(text.text(), TextPosition::new(offset as u32)))
        .collect()
}

// ---------------------------------------------------------------- success

#[test]
fn a_mapped_closed_file_reads_its_exact_bytes_and_utf16_positions() {
    let source = "第一行\nlet x = 1;\nconst emoji = \"🙂\";\n";
    let generation = Generation::new("main.ets", source);
    let io = mapping_io(BackingPolicy::trusted_files());
    let mapped = seam_generation(&io, generation.path());

    assert_eq!(mapped.backing(), TextBacking::Mapped, "the policy maps it");
    assert_eq!(mapped.text(), source, "byte for byte");
    assert_eq!(mapped.len(), source.len());
    assert_eq!(mapped.mapped_bytes(), source.len() as u64);

    // The line index is the same pure function of the same bytes, so the
    // mapped generation and an owned one over the same text answer identical
    // positions — including the astral-plane character, whose UTF-16 width is
    // two units rather than one.
    let owned = FileText::from(source);
    assert_eq!(positions(&mapped), positions(&owned));
    assert_eq!(
        mapped.line_index().line_count(),
        owned.line_index().line_count()
    );

    // Reading the bytes materialises nothing: the legacy `shared` currency is
    // the only caller that pays for a copy, and it pays exactly once.
    assert_eq!(mapped.owned_bytes(), 0, "no heap copy was made by reading");
    let shared = mapped.shared();
    assert_eq!(&*shared, source);
    assert!(Arc::ptr_eq(&shared, &mapped.shared()), "materialised once");
    assert_eq!(mapped.owned_bytes(), source.len() as u64);
    assert!(
        !mapped.shares_text_with(&owned),
        "an owned handle is a second allocation, not the mapping"
    );
    assert!(
        mapped.shares_text_with(&mapped.clone()),
        "a clone is the same mapping"
    );
}

#[test]
fn the_production_seam_publishes_mapped_inputs_and_parses_them_without_a_copy() {
    let corpus = Corpus::generate(CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    });
    let tempdir = tempfile::TempDir::new().expect("temporary project directory");
    let root = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the synthetic project");
    let source_path = corpus.source_path(&root, 0, 0);

    let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
    let io = Arc::new(mapping_io(BackingPolicy::trusted_files()));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io);
    host.preload_project();
    let snapshot = host.snapshot();

    let published = snapshot
        .inputs()
        .file_text(&source_path)
        .expect("the preload published the source");
    assert_eq!(
        published.backing(),
        TextBacking::Mapped,
        "the production publish path kept the mapping"
    );
    assert_eq!(
        published.text(),
        std::fs::read_to_string(&source_path).expect("read the fixture")
    );

    // The parse entry and the published input hold **one** generation, not two
    // copies of the file ('s rule, preserved for a mapped generation): the
    // parse's retained text is the input's own handle.
    let input_text = snapshot
        .inputs()
        .file_text(&source_path)
        .expect("published")
        .clone();
    let parsed = snapshot
        .parse_file(&source_path)
        .expect("the published file parses");
    assert!(
        parsed.text.shares_text_with(&input_text),
        "the cached parse retains the input's generation, not a copy of it"
    );

    // And parsing adds no owned bytes: the parser read the mapping in place.
    let before = input_text.owned_bytes();
    let reparsed = snapshot
        .parse_file(&source_path)
        .expect("the published file parses again");
    assert!(
        reparsed.output.green.text_len() > TextPosition::new(0),
        "the parse produced a real tree over the mapped generation"
    );
    assert_eq!(
        input_text.owned_bytes(),
        before,
        "parsing the file materialised nothing"
    );

    // A mapped generation the load never had to hand to a legacy `Arc<str>`
    // caller owns nothing in the heap at all: those are the files the mapping
    // is worth having for, and the rest are the measured cost of the legacy
    // currency.
    let clean = snapshot
        .inputs()
        .file_paths()
        .filter_map(|path| {
            snapshot
                .inputs()
                .file_text(path)
                .map(|text| (path.clone(), text.clone()))
        })
        .filter(|(_, text)| text.is_mapped() && text.owned_bytes() == 0)
        .count();
    let mapped = snapshot.backing_bytes().mapped_files;
    assert!(
        clean > 0,
        "the load path reads generations, so at least one mapped input owns no \
         heap copy (clean={clean}, mapped={mapped})"
    );
    println!("mapped inputs with no heap copy: {clean}/{mapped}");

    // The same file through an owned provider parses to the same output: the
    // backing is not part of the answer.
    let owned_project = Arc::new(ProjectModel::discover(&root).expect("discover again"));
    let mut owned_host = AnalysisHost::with_loader_io(
        owned_project,
        Arc::new(SdkModel::empty()),
        Arc::new(FsLoaderIo),
    );
    owned_host.preload_project();
    let owned_snapshot = owned_host.snapshot();
    let owned_parsed = owned_snapshot
        .parse_file(&source_path)
        .expect("the owned host parses it too");
    assert_eq!(
        parsed.output.as_ref(),
        owned_parsed.output.as_ref(),
        "a mapped generation and an owned one over the same bytes parse identically"
    );

    let backing = snapshot.backing_bytes();
    assert!(
        backing.mapped_files >= 1,
        "the file table reports its mapped inputs: {backing:?}"
    );
    assert!(
        backing.mapped_bytes >= published.mapped_bytes(),
        "the table's mapped bytes are the sum of its mapped generations"
    );
}

#[test]
fn open_edit_save_close_and_reopen_keep_every_generation_exact() {
    let corpus = Corpus::generate(CorpusSpec {
        modules: 1,
        files_per_module: 3,
        damaged: 0,
    });
    let tempdir = tempfile::TempDir::new().expect("temporary project directory");
    let root = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the synthetic project");
    let source_path = corpus.source_path(&root, 0, 0);

    let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
    let io = Arc::new(mapping_io(BackingPolicy::trusted_files()));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io);
    host.preload_project();

    // The closed file's generation before the editor touches anything.
    let closed = host
        .snapshot()
        .inputs()
        .file_text(&source_path)
        .expect("published")
        .clone();
    assert_eq!(closed.backing(), TextBacking::Mapped);
    let closed_text = closed.text().to_string();

    // Open the file as an editor overlay and edit it. The overlay is a
    // generation of its own; the closed mapped generation is untouched.
    let uri = arkts_lsp::text::path_to_uri(&source_path);
    let mut document =
        arkts_lsp::text::Document::from_path(uri.clone(), &source_path, 1, &closed_text);
    let edited = format!("{closed_text}\nconst added = 1;\n");
    document
        .apply_changes(
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: edited.clone(),
            }],
        )
        .expect("apply the edit");
    assert_eq!(document.text(), edited);
    host.open_document(document);

    // The open overlay is what a **query** reads — it is layered in front of
    // the frozen inputs, not written into them — and the closed generation
    // still answers exactly the bytes it captured.
    let open_snapshot = host.snapshot();
    let parsed_open = open_snapshot
        .parse_uri(&uri)
        .expect("the overlay is the generation a query parses");
    assert_eq!(parsed_open.text.text(), edited);
    let documents = open_snapshot.open_documents();
    let query_view = LayeredView::frozen(&documents, open_snapshot.inputs());
    let open = query_view
        .file_text(&source_path)
        .expect("the overlay answers for its path");
    assert_eq!(open.text(), edited);
    assert_eq!(
        open_snapshot
            .inputs()
            .file_text(&source_path)
            .expect("the closed input is still published")
            .text(),
        closed_text,
        "opening a buffer does not rewrite the file's published generation"
    );
    assert_eq!(closed.text(), closed_text, "the old generation is exact");
    assert!(open_snapshot.parse_file(&source_path).is_some());

    // Save publishes the overlay's own generation and leaves the document open.
    assert!(host.save(&uri));
    assert_eq!(
        host.snapshot()
            .inputs()
            .file_text(&source_path)
            .expect("saved")
            .text(),
        edited
    );

    // Close: the saved text is the file's fallback, and the closed generation
    // the session started with is still exactly itself.
    assert!(host.close(&uri));
    let closed_again = host
        .snapshot()
        .inputs()
        .file_text(&source_path)
        .expect("published after close")
        .clone();
    assert_eq!(
        closed_again.text(),
        edited,
        "the fallback is the saved text"
    );
    assert_eq!(
        closed.text(),
        closed_text,
        "and the first generation is exact"
    );

    // Reopen: a fresh overlay over the saved text, and the same coordinates.
    let reopened = arkts_lsp::text::Document::from_path(uri.clone(), &source_path, 3, &edited);
    assert_eq!(
        positions(&FileText::from(reopened.text())),
        positions(&closed_again)
    );
    host.open_document(reopened);
    assert_eq!(
        host.snapshot()
            .inputs()
            .file_text(&source_path)
            .expect("reopened")
            .text(),
        edited
    );
}

/// How long the publisher waits for the reader's first **completed** read
/// before it treats the reader as starved.
///
/// The read itself is microseconds of work; the bound is this generous because
/// it only ever runs out on a machine loaded enough to keep a runnable thread
/// off a CPU for that long, and a test that meets that should say so rather
/// than hang a harness that has no timeout of its own. It is the same order as
/// the protocol tests' `MESSAGE_TIMEOUT`.
const READER_FIRST_READ_WAIT: Duration = Duration::from_secs(30);

/// How long the publisher waits for the reader between two generations while it
/// is still waiting for that first read.
///
/// The wait itself is on the reader's own event and returns the moment that
/// event arrives; this is only the cadence at which a new generation keeps
/// replacing the file under the old handle, so the old generation stays the
/// generation being read while the reader is late. Nothing here is a sleep the
/// test's correctness depends on: the correctness is the event below, the
/// cadence is the stress.
const REPUBLISH_CADENCE: Duration = Duration::from_millis(20);

/// An old generation is read while new ones are published over the same path:
/// the mapped inode is kept alive by the mapping itself, so the reader never
/// sees a torn or truncated generation, and every new read sees the file as it
/// is now.
///
/// The publisher waits for the reader's first **completed** read — an
/// observable event, bounded by [`READER_FIRST_READ_WAIT`] — instead of closing
/// its window after a fixed number of rounds and hoping the reader thread was
/// scheduled inside it.
#[test]
fn an_old_generation_is_read_safely_while_new_ones_are_published() {
    let source = "x".repeat(4096);
    let generation = Generation::new("concurrent.ets", &source);
    let io = mapping_io(BackingPolicy::trusted_files());
    let old = seam_generation(&io, generation.path());
    assert_eq!(old.backing(), TextBacking::Mapped);
    let expected_lines = old.line_index().line_count();

    let stop = Arc::new(AtomicBool::new(false));
    // The reader's progress is observable, which is what tells a reader that
    // was merely scheduled late apart from one whose read path never ran:
    // `started` is stored by the thread's first statement, and `first_read` is
    // sent once its first completed read is behind it.
    let started = Arc::new(AtomicBool::new(false));
    let (first_read, first_read_heard) = std::sync::mpsc::channel();
    let reader = {
        let old = old.clone();
        let stop = Arc::clone(&stop);
        let started = Arc::clone(&started);
        std::thread::spawn(move || {
            started.store(true, Ordering::Release);
            let mut reads = 0u64;
            while !stop.load(Ordering::Relaxed) {
                assert_eq!(old.text().len(), 4096);
                assert_eq!(old.line_index().line_count(), expected_lines);
                reads += 1;
                if reads == 1 {
                    // A send with no receiver only means this test is over.
                    let _ = first_read.send(());
                }
            }
            reads
        })
    };

    // Publish generations over the path and wait, within bounds, for the reader
    // to have completed a read. The wait blocks the publisher, so on a loaded
    // machine the reader is handed the CPU while the publisher is parked on the
    // reader's own event; the eight sizes are this test's publish sequence, and
    // the rounds past them only exist to keep the old generation under
    // replacement until the reader is heard from or the bound is spent.
    let deadline = Instant::now() + READER_FIRST_READ_WAIT;
    let mut published = 0usize;
    let mut waited = Duration::ZERO;
    let mut heard = false;
    let mut gone = false;
    let mut out_of_time = false;
    // Sampled when the bound is spent, not after the join below: a thread that
    // was starved for the whole wait may still start once `stop` is set, and
    // the diagnosis has to describe the wait, not what happened after it.
    let mut never_started = false;
    while published < 8 || (!heard && !gone && !out_of_time) {
        let size = 1024 + published % 8;
        generation.replace_atomically(&"y".repeat(size));
        let fresh = seam_generation(&io, generation.path());
        assert_eq!(
            fresh.text().len(),
            size,
            "a new read sees the generation the path names now"
        );
        assert_eq!(old.text().len(), 4096, "and the old handle never moves");
        published += 1;

        if heard || gone || out_of_time {
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            out_of_time = true;
            never_started = !started.load(Ordering::Acquire);
            continue;
        }
        let before = Instant::now();
        let outcome = first_read_heard.recv_timeout(remaining.min(REPUBLISH_CADENCE));
        waited += before.elapsed();
        match outcome {
            Ok(()) => heard = true,
            // The reader exited: it either panicked on the read path or ran a
            // loop that never read. `join` below carries whichever it was.
            Err(RecvTimeoutError::Disconnected) => gone = true,
            // One cadence with no read: publish the next generation and keep
            // waiting. The publisher is parked, not spinning, so this is the
            // reader's chance to run rather than a race against it.
            Err(RecvTimeoutError::Timeout) => {}
        }
    }

    stop.store(true, Ordering::Relaxed);
    let reads = reader.join().expect("the reader thread finishes");
    assert!(
        reads > 0,
        "the reader never read the old generation after {waited:?} of waiting \
         across {published} generation(s) over {}: {}",
        generation.path().display(),
        if gone {
            "the reader thread exited without completing a read — the read path \
             or the loop itself regressed, not a scheduling delay"
        } else if never_started {
            "the thread never started — it was not scheduled within the wait, so \
             the read path was never given a chance"
        } else {
            "the thread was scheduled but completed no read — a read-path \
             regression, or a reader starved for longer than the wait"
        }
    );
}

// ---------------------------------------------------------------- boundary

#[test]
fn the_empty_file_and_the_byte_limit_are_the_owned_fallbacks_boundary() {
    // Empty: there is no page to fault in, so the empty generation is the
    // honest representation and the reason is recorded.
    let empty = Generation::new("empty.ets", "");
    let io = mapping_io(BackingPolicy::trusted_files());
    let text = seam_generation(&io, empty.path());
    assert_eq!(text.backing(), TextBacking::Owned);
    assert!(text.is_empty());
    assert_eq!(
        io.ledger().counts().refusals.get(&OwnedReason::Empty),
        Some(&1)
    );

    // Exactly at the limit maps; one byte past it does not, and the read still
    // answers every byte through the owned fallback.
    let at_limit = Generation::new("at_limit.ets", "0123456789");
    let exact = mapping_io(BackingPolicy::trusted_files().with_limit(10));
    let mapped = seam_generation(&exact, at_limit.path());
    assert_eq!(mapped.backing(), TextBacking::Mapped);
    assert_eq!(mapped.text(), "0123456789");

    let past = mapping_io(BackingPolicy::trusted_files().with_limit(9));
    let owned = seam_generation(&past, at_limit.path());
    assert_eq!(owned.backing(), TextBacking::Owned);
    assert_eq!(owned.text(), "0123456789", "the answer is unchanged");
    assert_eq!(
        past.ledger().counts().refusals.get(&OwnedReason::TooLarge),
        Some(&1)
    );
    assert_eq!(past.ledger().counts().owned_bytes, 10);
}

#[test]
fn the_owned_mode_is_the_default_and_every_workspace_file_takes_it() {
    let generation = Generation::new("main.ets", "let x = 1;\n");
    let io = mapping_io(BackingPolicy::default());
    let text = seam_generation(&io, generation.path());

    assert_eq!(text.backing(), TextBacking::Owned, "the measured default");
    assert_eq!(text.text(), "let x = 1;\n");
    assert_eq!(text.mapped_bytes(), 0);
    assert_eq!(
        io.ledger()
            .counts()
            .refusals
            .get(&OwnedReason::MappingDisabled),
        Some(&1),
        "the default records why it did not map, so a report can say so"
    );
    assert_eq!(io.ledger().counts().mapped_files, 0);
}

#[test]
fn unicode_and_utf16_positions_are_identical_across_backings() {
    // One line per shape the UTF-16 conversion has to get right: BMP
    // multi-byte characters, an astral-plane character (two UTF-16 units), a
    // CRLF pair and a lone newline at the end.
    let source = "αβγ\n🙂🙂\nconst a = 1;\r\nconst b = 2;\n";
    let generation = Generation::new("unicode.ets", source);
    let io = mapping_io(BackingPolicy::trusted_files());
    let mapped = seam_generation(&io, generation.path());
    assert_eq!(mapped.backing(), TextBacking::Mapped);

    let owned = FileText::from(source);
    let mapped_positions = positions(&mapped);
    let owned_positions = positions(&owned);
    assert_eq!(mapped_positions, owned_positions);

    // And the inverse conversion agrees too, on every position the forward one
    // produced.
    for (offset, position) in mapped_positions.iter().enumerate() {
        assert_eq!(
            mapped.line_index().offset(mapped.text(), *position),
            owned.line_index().offset(owned.text(), *position),
            "offset {offset} round-trips identically"
        );
    }
}

#[test]
fn cache_budgets_change_recomputation_counts_and_never_the_answer() {
    let source = "let shared = 1;\n";
    let generation = Generation::new("budget.ets", source);
    let io = mapping_io(BackingPolicy::trusted_files());
    let expected = seam_generation(&io, generation.path()).text().to_string();

    for (label, budget) in [("zero", 0u64), ("too small", 4), ("default", 64)] {
        let io = mapping_io_with_cache(BackingPolicy::trusted_files(), budget);
        let first = seam_generation(&io, generation.path());
        let second = seam_generation(&io, generation.path());

        assert_eq!(first.text(), expected, "budget {label} answers the bytes");
        assert_eq!(second.text(), expected);
        assert_eq!(first.backing(), TextBacking::Mapped, "budget {label}");

        let counts = io.ledger().counts();
        let reused = counts.reused_generations;
        let cached = io.generations().len();
        match budget {
            0 => {
                assert_eq!(cached, 0, "a zero budget retains nothing");
                assert_eq!(reused, 0, "and every read is a fresh mapping");
                assert_eq!(
                    counts.mapped_bytes,
                    (source.len() as u64) * 2,
                    "so budget {label} materialises two generations, one per read"
                );
            }
            4 => {
                assert_eq!(cached, 0, "a budget below one generation retains nothing");
                assert_eq!(reused, 0);
                assert_eq!(
                    counts.mapped_bytes,
                    (source.len() as u64) * 2,
                    "and it also re-maps every read"
                );
            }
            _ => {
                assert_eq!(cached, 1, "the default budget retains the generation");
                assert_eq!(reused, 1, "so the second read recomputes nothing");
                assert_eq!(
                    counts.mapped_bytes,
                    source.len() as u64,
                    "and one generation is materialised for two reads"
                );
            }
        }
    }
}

// ---------------------------------------------------------------- failure

#[test]
fn an_atomic_replace_is_a_new_generation_and_the_old_one_stays_readable() {
    let generation = Generation::new("replace.ets", "before\n");
    let io = mapping_io_with_cache(BackingPolicy::trusted_files(), 64);
    let before = seam_generation(&io, generation.path());
    assert_eq!(before.backing(), TextBacking::Mapped);

    generation.replace_atomically("after\n");

    let after = seam_generation(&io, generation.path());
    assert_eq!(after.text(), "after\n", "the new read sees the new file");
    assert_eq!(before.text(), "before\n", "the old generation is exact");
    assert!(
        !before.shares_text_with(&after),
        "they are different generations"
    );
    let counts = io.ledger().counts();
    assert_eq!(
        counts.stale_generations, 1,
        "the replaced entry was dropped"
    );
    assert_eq!(
        counts.refusals.get(&OwnedReason::ChangedOnDisk),
        Some(&1),
        "and the reason is recorded"
    );
}

#[test]
fn a_deleted_file_leaves_the_old_generation_readable_and_a_new_read_missing() {
    let generation = Generation::new("delete.ets", "still here\n");
    let io = mapping_io_with_cache(BackingPolicy::trusted_files(), 64);
    let before = seam_generation(&io, generation.path());
    assert_eq!(before.backing(), TextBacking::Mapped);

    std::fs::remove_file(generation.path()).expect("delete the file");

    assert_eq!(
        before.text(),
        "still here\n",
        "the mapping keeps the inode alive, so nothing dangles"
    );

    // The next read is the one that must not hand the stale mapping out: it
    // drops the cached generation, records why, and reports the file missing.
    let error = SeamMemo::new()
        .read_file_text(&io, generation.path())
        .expect_err("a deleted file is not a generation");
    assert!(
        error.is_not_found(),
        "and it is reported as missing: {error:?}"
    );
    let counts = io.ledger().counts();
    assert_eq!(counts.stale_generations, 1);
    assert!(
        counts.refusals.contains_key(&OwnedReason::ChangedOnDisk),
        "the cached generation was dropped rather than handed out again: {counts:?}"
    );
    assert_eq!(io.generations().len(), 0, "and it is no longer retained");
}

/// Windows refuses `SetEndOfFile` while the seam's mapping is live
/// (`ERROR_USER_MAPPED_FILE`), so the in-place shrink hazard cannot be staged
/// there. Atomic replacement still covers a shorter generation on Windows.
#[cfg(unix)]
#[test]
fn an_in_place_truncation_is_never_read_through() {
    let generation = Generation::new("truncate.ets", "0123456789");
    let io = mapping_io_with_cache(BackingPolicy::trusted_files(), 64);
    let before = seam_generation(&io, generation.path());
    assert_eq!(before.backing(), TextBacking::Mapped);
    assert!(generation_still_matches(before.mapped().expect("mapped")));

    generation.truncate_in_place(3);

    // The cached generation is *not* handed out again: the identity check drops
    // it, and the fresh read sees the shortened generation. Reading the old
    // mapping here would be exactly the `SIGBUS` this seam exists to avoid, so
    // the assertion is on the check, never on the stale bytes.
    assert!(
        !generation_is_safe_to_read(before.mapped().expect("mapped")),
        "a truncated file may fault past its new end"
    );
    let after = seam_generation(&io, generation.path());
    assert_eq!(after.text(), "012");
    let counts = io.ledger().counts();
    assert_eq!(counts.stale_generations, 1);
    assert_eq!(counts.refusals.get(&OwnedReason::ChangedOnDisk), Some(&1));
}

#[test]
fn unreadable_and_non_utf8_files_take_the_owned_fallback_or_fail_honestly() {
    // A file that cannot be opened is not mapped and the read reports why.
    let missing = PathBuf::from("/definitely/not/here/generation.ets");
    let io = mapping_io(BackingPolicy::trusted_files());
    let error = SeamMemo::new()
        .read_file_text(&io, &missing)
        .expect_err("a missing file has no generation");
    assert!(error.is_not_found());
    assert_eq!(
        io.ledger().counts().refusals.get(&OwnedReason::Unreadable),
        Some(&1),
        "the mapping refusal is recorded before the read's own failure"
    );

    // A directory is not a regular file: the policy refuses it and the owned
    // fallback reports the read failure the seam always reported.
    let dir = tempfile::TempDir::new().expect("temporary directory");
    let io = mapping_io(BackingPolicy::trusted_files());
    let error = SeamMemo::new()
        .read_file_text(&io, dir.path())
        .expect_err("a directory is not text");
    assert!(!error.is_not_found(), "it exists, it is just not a file");
    assert_eq!(
        io.ledger()
            .counts()
            .refusals
            .get(&OwnedReason::NotRegularFile),
        Some(&1)
    );

    // Invalid UTF-8: a mapping cannot repair it, so the refusal is explicit and
    // the owned read is the one that reports the encoding failure.
    let dir = tempfile::TempDir::new().expect("temporary directory");
    let path = dir.path().join("bad.ets");
    std::fs::write(&path, [0xff, 0xfe, 0x00]).expect("write invalid utf-8");
    let io = mapping_io(BackingPolicy::trusted_files());
    let error = SeamMemo::new()
        .read_file_text(&io, &path)
        .expect_err("invalid utf-8 is not text");
    assert!(error.to_string().contains("UTF-8"), "{error:?}");
    assert_eq!(
        io.ledger().counts().refusals.get(&OwnedReason::NotUtf8),
        Some(&1)
    );
}

// ---------------------------------------------------------------- cleanup

#[test]
fn the_last_reference_releases_the_mapping() {
    let generation = Generation::new("release.ets", "let x = 1;\n");
    let io = mapping_io(BackingPolicy::trusted_files());
    let text = seam_generation(&io, generation.path());
    let mapped: Arc<MappedFile> = Arc::clone(text.mapped().expect("mapped"));
    let weak: Weak<MappedFile> = Arc::downgrade(&mapped);

    drop(mapped);
    assert!(weak.upgrade().is_some(), "the generation still holds it");
    drop(text);
    assert!(
        weak.upgrade().is_none(),
        "the last reference released the mapping"
    );
}

#[test]
fn eviction_a_dropped_decorator_and_a_failed_read_all_release_their_mappings() {
    // Eviction: a budget that holds one generation releases the other.
    let first = Generation::new("first.ets", "1111");
    let second = Generation::new("second.ets", "2222");
    let cache = GenerationCache::new(4);
    let one = open_mapped_generation(first.path(), 64).expect("map");
    let two = open_mapped_generation(second.path(), 64).expect("map");
    let weak_one: Weak<MappedFile> = Arc::downgrade(&one);
    let weak_two: Weak<MappedFile> = Arc::downgrade(&two);
    assert!(cache.insert(first.path(), Arc::clone(&one)));
    assert!(
        cache.insert(second.path(), Arc::clone(&two)),
        "evicts `one`"
    );
    drop(one);
    drop(two);
    assert!(
        weak_one.upgrade().is_none(),
        "the evicted generation was released"
    );
    assert!(
        weak_two.upgrade().is_some(),
        "the retained one is still held"
    );
    cache.clear();
    assert!(weak_two.upgrade().is_none(), "clearing releases it too");

    // A dropped decorator releases everything it retained.
    let io = mapping_io_with_cache(BackingPolicy::trusted_files(), 64);
    let text = seam_generation(&io, first.path());
    let weak = Arc::downgrade(text.mapped().expect("mapped"));
    drop(text);
    assert!(
        weak.upgrade().is_some(),
        "the decorator's cache retains the generation"
    );
    drop(io);
    assert!(
        weak.upgrade().is_none(),
        "dropping the decorator releases its retained mappings"
    );

    // A failed read retains nothing: the memo holds a failure, not a mapping.
    let io = mapping_io(BackingPolicy::trusted_files());
    let memo = SeamMemo::new();
    assert!(memo.read_file_text(&io, first.path()).is_ok());
    assert!(memo.read_file_text(&io, Path::new("/nowhere.ets")).is_err());
    assert_eq!(memo.text_count(), 1, "only the successful read is retained");
    assert!(memo.holds_text(Path::new("/nowhere.ets")));
    assert!(memo.held_file_text(Path::new("/nowhere.ets")).is_none());
}

// ---------------------------------------------------------------- report

#[test]
fn the_backing_report_states_every_category_with_its_availability() {
    let mapped_file = Generation::new("mapped.ets", "0123456789");
    let owned_file = Generation::new("owned.ets", "let x = 1;\n");
    let io = mapping_io(BackingPolicy::trusted_files());
    assert_eq!(
        seam_generation(&io, mapped_file.path()).backing(),
        TextBacking::Mapped
    );
    assert_eq!(
        seam_generation(&io, owned_file.path()).backing(),
        TextBacking::Mapped
    );

    // A second decorator that refuses everything gives the owned side a real
    // number instead of zero.
    let owned_io = mapping_io(BackingPolicy::default());
    assert_eq!(
        seam_generation(&owned_io, owned_file.path()).backing(),
        TextBacking::Owned
    );

    let mut counts = io.ledger().counts();
    counts.owned_bytes = owned_io.ledger().counts().owned_bytes;
    counts.owned_files = owned_io.ledger().counts().owned_files;

    let readings = memory_readings(&counts);
    let named: Vec<&str> = readings.iter().map(|reading| reading.name).collect();
    assert_eq!(
        named,
        vec![
            "heap-owned-text",
            "file-backed-mapped",
            "private-dirty",
            "shared-clean",
            "file-backed-resident",
            "os-page-faults",
        ],
        "the four §9.1 categories plus the page-fault line, in report order"
    );

    let heap = &readings[0];
    assert_eq!(heap.bytes, Some(owned_file_len()));
    assert!(heap.availability.is_measured());
    assert_eq!(
        readings[1].bytes,
        Some(10 + owned_file_len()),
        "both fixtures were mapped by the trusted policy"
    );
    for reading in &readings[2..5] {
        assert!(
            !reading.availability.is_measured(),
            "{} is not measurable per mapping in this build",
            reading.name
        );
        assert!(
            reading.bytes.is_none(),
            "an unavailable category has no number"
        );
    }
    assert_eq!(
        readings[5].availability.is_measured(),
        arkts_lsp::text::PageFaults::current().is_some(),
        "the page-fault line reports availability, never a substitute number"
    );

    // RSS is reported beside the categories, never as one of them.
    let sample = arkts_lsp_test_support::metrics::sample();
    println!(
        "backing report: owned={} mapped={} retained={} rss={:?}",
        counts.owned_bytes,
        counts.mapped_bytes,
        io.generations().len(),
        sample.rss_bytes
    );
}

/// The owned generation's byte count in the report fixture.
fn owned_file_len() -> u64 {
    "let x = 1;\n".len() as u64
}

#[test]
fn the_backing_policy_choices_are_the_ones_the_contract_names() {
    let generation = Generation::new("policy.ets", "let x = 1;\n");

    // Owned: never maps, whatever the path — not even a stat.
    assert_eq!(
        BackingPolicy::owned().decide(generation.path()),
        BackingDecision::Owned(OwnedReason::MappingDisabled)
    );

    // Immutable generations: only a declared root maps.
    let root = generation.path().parent().expect("parent").to_path_buf();
    let immutable = BackingPolicy::immutable_generations([root]);
    assert_eq!(immutable.decide(generation.path()), BackingDecision::Map);
    assert!(open_mapped_generation(generation.path(), immutable.limit()).is_ok());
    let outside = BackingPolicy::immutable_generations([PathBuf::from("/some/other/root")]);
    assert_eq!(
        outside.decide(generation.path()),
        BackingDecision::Owned(OwnedReason::NotAnImmutableGeneration)
    );

    // Trusted files: maps, within the limit.
    assert_eq!(
        BackingPolicy::trusted_files().decide(generation.path()),
        BackingDecision::Map
    );
    assert!(open_mapped_generation(generation.path(), 64).is_ok());
    assert_eq!(
        open_mapped_generation(generation.path(), 1).err(),
        Some(OwnedReason::TooLarge)
    );
    assert_eq!(
        BackingPolicy::trusted_files().mode(),
        &MappingMode::TrustedFiles
    );
}

// ---------------------------------------------------------------- 10k report

/// The 10k-scale owned vs mapped comparison, opt-in because it loads ten
/// thousand real files.
///
/// It is requested with `HAPX_BACKING_LAYER=10k`; without the request it prints
/// the opt-in skip line and returns, so the default `cargo test` never pays for
/// it. The assertions are the deterministic ones — the file table's backing
/// counts, the cache budget's retention, and a released mapping — never a wall
/// time or an RSS threshold.
#[test]
fn the_10k_layer_reports_owned_versus_mapped_with_deterministic_gates() {
    if std::env::var("HAPX_BACKING_LAYER").as_deref() != Ok("10k") {
        optin::skip("the 10k owned/mapped comparison is requested with HAPX_BACKING_LAYER=10k");
        return;
    }
    let spec = ScaleSpec::boundary_files(10_000);
    let corpus = ScaleCorpus::new(spec).expect("the 10k spec is valid");
    let tempdir = tempfile::TempDir::new().expect("temporary project directory");
    let root = tempdir.path().to_path_buf();
    let summary = corpus.write(&root).expect("write the 10k corpus");

    let measure = |policy: BackingPolicy, budget: u64| {
        let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
        let io = Arc::new(mapping_io_with_cache(policy, budget));
        let mut host =
            AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
        host.preload_project();
        let snapshot = host.snapshot();
        let backing = snapshot.backing_bytes();
        let ledger = io.ledger().counts();
        let retained = io.generations().len();
        let retained_bytes = io.generations().bytes();
        let rss = arkts_lsp_test_support::metrics::sample().rss_bytes;
        (
            backing,
            ledger,
            retained,
            retained_bytes,
            rss,
            snapshot.parse_cache().resident_bytes(),
            snapshot.cache_external_pinned_parse_bytes(),
            snapshot.provider_reads(),
        )
    };

    let (owned_backing, owned_ledger, _, _, owned_rss, owned_parse, owned_pinned, _) =
        measure(BackingPolicy::owned(), 0);
    let (
        mapped_backing,
        mapped_ledger,
        retained,
        retained_bytes,
        mapped_rss,
        mapped_parse,
        mapped_pinned,
        mapped_reads,
    ) = measure(BackingPolicy::trusted_files(), 8 * 1024 * 1024);
    // The same table under a budget far below its mapped total: retention is
    // bounded by the budget, not by how many closed files the load visited.
    let (small_backing, _, small_retained, small_retained_bytes, _, _, _, _) =
        measure(BackingPolicy::trusted_files(), 64 * 1024);

    assert_eq!(
        owned_backing.mapped_files, 0,
        "the owned policy maps nothing at all"
    );
    assert!(
        owned_ledger
            .refusals
            .contains_key(&OwnedReason::MappingDisabled)
    );
    assert!(
        mapped_backing.mapped_files > 0,
        "the mapped policy published mapped inputs"
    );
    assert_eq!(
        mapped_backing.mapped_files + mapped_backing.owned_files,
        owned_backing.owned_files,
        "the same file table either way: the backing never changes what is published"
    );
    assert_eq!(
        mapped_backing.mapped_bytes, mapped_ledger.mapped_bytes,
        "the table's mapped bytes and the seam's are one fact"
    );
    assert!(
        retained_bytes <= 8 * 1024 * 1024,
        "the generation cache stayed inside its byte budget"
    );
    assert_eq!(
        small_backing.mapped_files, mapped_backing.mapped_files,
        "the budget changes what is retained, never what is published"
    );
    assert!(
        small_retained_bytes <= 64 * 1024,
        "a small budget stays inside itself: retained={small_retained_bytes}"
    );
    assert!(
        small_retained < mapped_backing.mapped_files,
        "and it retains fewer generations than the table published, so the \
         mappings do not accumulate with the number of closed files visited \
         (retained={small_retained}, published={})",
        mapped_backing.mapped_files
    );
    assert!(
        small_retained_bytes < mapped_backing.mapped_bytes,
        "the retained mapped bytes are a fraction of the table's, which is the \
         whole point of a byte budget rather than a per-file lifetime"
    );

    assert_eq!(
        mapped_reads, 0,
        "the published snapshot's query phase reads no provider"
    );
    println!(
        "10k backing report: files={} source_bytes={} owned={{files={},bytes={},parse_resident={},\
         cache_external_pinned={}}} mapped={{files={},bytes={},table_owned_bytes={},parse_resident={},\
         cache_external_pinned={}}} retained={} retained_bytes={} rss={{owned={:?},mapped={:?}}}",
        summary.files,
        summary.source_bytes,
        owned_backing.owned_files,
        owned_ledger.owned_bytes,
        owned_parse,
        owned_pinned,
        mapped_backing.mapped_files,
        mapped_backing.mapped_bytes,
        mapped_backing.owned_bytes,
        mapped_parse,
        mapped_pinned,
        retained,
        retained_bytes,
        owned_rss,
        mapped_rss,
    );
    println!(
        "10k budget gate: mapped_bytes={} retained_bytes={} at 8 MiB, \
         retained_bytes={} retained={} at 64 KiB",
        mapped_backing.mapped_bytes, retained_bytes, small_retained_bytes, small_retained,
    );
    for reading in memory_readings(&mapped_ledger) {
        println!(
            "  {}: {:?} ({}) [{}]",
            reading.name,
            reading.bytes,
            reading.note,
            match reading.availability {
                arkts_lsp::text::Availability::Measured => "measured",
                arkts_lsp::text::Availability::Unavailable(reason) => reason,
            }
        );
    }
}

/// The hermetic half of the 10k report: the same gates on a corpus small enough
/// for the default run, so the shape is pinned even when the 10k layer is not
/// requested.
#[test]
fn the_scale_gates_hold_on_a_small_hermetic_corpus() {
    let spec = ScaleSpec::boundary_files(64);
    let corpus = ScaleCorpus::new(spec).expect("the spec is valid");
    let tempdir = tempfile::TempDir::new().expect("temporary project directory");
    let root = tempdir.path().to_path_buf();
    corpus.write(&root).expect("write the corpus");

    let project = Arc::new(ProjectModel::discover(&root).expect("discover the project"));
    let io = Arc::new(mapping_io_with_cache(
        BackingPolicy::trusted_files(),
        4 * 1024,
    ));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
    host.preload_project();
    let snapshot = host.snapshot();

    let backing = snapshot.backing_bytes();
    assert!(backing.mapped_files > 0);
    assert_eq!(
        backing.mapped_files + backing.owned_files,
        snapshot.inputs().file_count()
    );
    assert!(
        io.generations().bytes() <= 4 * 1024,
        "the cache never exceeds its budget"
    );

    // The derived retention the parse cache does **not** count is reported
    // beside the source backing, so the steady-memory shape is one report:
    // file table + source backing + configured caches + cache-external pins.
    println!(
        "scale backing: files={} mapped_files={} mapped_bytes={} owned_bytes={} \
         cache_bytes={} parse_resident={} pinned_parse={} cache_external_pinned={}",
        snapshot.inputs().file_count(),
        backing.mapped_files,
        backing.mapped_bytes,
        backing.owned_bytes,
        io.generations().bytes(),
        snapshot.parse_cache().resident_bytes(),
        snapshot.pinned_parse_bytes(),
        snapshot.cache_external_pinned_parse_bytes(),
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the query phase of a published snapshot reads no provider at all"
    );

    // The query phase reads nothing at all, mapped or owned.
    let snapshot: &AnalysisSnapshot = &snapshot;
    let documents = snapshot.open_documents();
    let view = LayeredView::frozen(&documents, snapshot.inputs());
    assert_eq!(
        view.misses(),
        0,
        "a frozen query view has no provider to read"
    );
}

/// A transaction that publishes a mapped generation keeps it mapped, and one
/// that republishes the same bytes is not a change.
#[test]
fn publishing_a_generation_through_a_transaction_keeps_it_mapped() {
    let generation = Generation::new("publish.ets", "let x = 1;\n");
    let io = mapping_io(BackingPolicy::trusted_files());
    let text = seam_generation(&io, generation.path());
    assert_eq!(text.backing(), TextBacking::Mapped);

    let mut inputs = Inputs::new();
    let mut transaction = InputTransaction::new();
    transaction.set_file_text(generation.path(), text.clone(), None, None);
    transaction.apply(&mut inputs);

    assert_eq!(
        inputs
            .file_text(generation.path())
            .expect("published")
            .backing(),
        TextBacking::Mapped,
        "the published generation is the mapping, not a copy"
    );
    assert_eq!(
        inputs.backing_bytes().mapped_bytes,
        text.mapped_bytes(),
        "and the table reports it as file-backed"
    );
    assert_eq!(inputs.backing_bytes().owned_bytes, 0);

    // Republishing the same bytes is not a change: the content revision and the
    // generation both stay.
    let before = inputs.revision_of(generation.path());
    let mut again = InputTransaction::new();
    again.set_file_text(generation.path(), text.clone(), None, None);
    let delta = again.apply(&mut inputs);
    assert!(delta.is_empty(), "identical content is not a change");
    assert_eq!(inputs.revision_of(generation.path()), before);
    assert_eq!(
        inputs
            .file_text(generation.path())
            .expect("still published")
            .backing(),
        TextBacking::Mapped
    );
}

/// The `heap-owned-text` line counts the seam's **owned fallbacks** only; a
/// mapped generation's compatibility `shared()` copy is heap the table records
/// and the seam ledger does not.
///
/// This is the measurement behind the report's wording: printing only
/// `heap-owned-text` for a mapped run would claim the whole corpus avoids the
/// heap, when a legacy `Arc<str>` caller materialises a real copy per mapped
/// generation it touches. The table's own `owned_bytes` is where that copy is
/// reported, so the 10k report prints both numbers.
#[test]
fn a_mapped_generations_shared_copy_is_reported_by_the_table_not_the_seam_ledger() {
    let source = "let x = 1;\n";
    let generation = Generation::new("shared-copy.ets", source);
    let io = mapping_io(BackingPolicy::trusted_files());
    let text = seam_generation(&io, generation.path());
    assert_eq!(text.backing(), TextBacking::Mapped, "the policy maps it");

    let mut inputs = Inputs::new();
    let mut transaction = InputTransaction::new();
    transaction.set_file_text(generation.path(), text.clone(), None, None);
    transaction.apply(&mut inputs);

    // Nobody has asked for the legacy `Arc<str>` yet: the generation is pure
    // file backing and both ledgers agree there is no heap.
    assert_eq!(text.owned_bytes(), 0);
    assert_eq!(inputs.backing_bytes().owned_bytes, 0);
    assert_eq!(io.ledger().counts().owned_bytes, 0);

    // The legacy currency materialises the copy once, and it is real heap: the
    // table reports it, while the seam ledger — and therefore the
    // `heap-owned-text` line — still reads zero for this mapped file.
    let shared = text.shared();
    assert_eq!(&*shared, source);
    assert_eq!(text.owned_bytes(), source.len() as u64);
    assert_eq!(
        inputs.backing_bytes().owned_bytes,
        source.len() as u64,
        "the table counts the materialised copy"
    );
    assert_eq!(
        inputs.backing_bytes().mapped_bytes,
        source.len() as u64,
        "without relabelling the file itself as owned"
    );
    assert_eq!(
        io.ledger().counts().owned_bytes,
        0,
        "the seam never took an owned fallback"
    );
    let readings = memory_readings(&io.ledger().counts());
    let heap = readings
        .iter()
        .find(|reading| reading.name == "heap-owned-text")
        .expect("the report names the category");
    assert_eq!(
        heap.bytes,
        Some(0),
        "which is exactly why a mapped run must also print backing.owned_bytes"
    );
}
