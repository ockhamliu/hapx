//! Persistent documentation bodies and their progressively enhanced index.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    fs::OpenOptions,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use fs2::FileExt as _;
use rayon::prelude::*;
use sha2::{Digest as _, Sha256};
use tantivy::{
    Index, IndexReader, IndexWriter, TantivyDocument, Term,
    collector::TopDocs,
    doc,
    indexer::NoMergePolicy,
    query::{BooleanQuery, BoostQuery, Occur, Query, TermQuery},
    schema::{
        Field, IndexRecordOption, STORED, Schema, TextFieldIndexing, TextOptions, Value as _,
    },
    tokenizer::{LowerCaser, NgramTokenizer, SimpleTokenizer, TextAnalyzer, TokenizerManager},
};

use crate::{doc::DocTree, outline};

type PageDownloader<'a> = &'a (dyn Fn(&str, bool) -> Result<String> + Sync);

const TOKENIZER: &str = "hapx_bigram";
/// Word-level tokenizer for code bodies: identifiers are dictionary words, so
/// they are indexed whole instead of being expanded into bigram terms.
const TOKENIZER_CODE: &str = "hapx_word";
/// The current index directory. A `VERSION_FILE` inside it gates schema
/// changes, so the directory name stays stable across incompatible versions.
const INDEX_DIR: &str = "index";
const LEGACY_INDEX_DIR: &str = "index-v2";
const INDEX_BUILD_DIR: &str = "index.building";
const INDEX_BACKUP_DIR: &str = "index.previous";
const INDEX_LOCK_FILE: &str = ".index.lock";
const CATALOG_LOCK_FILE: &str = ".catalog.lock";
/// Format version of the on-disk index. Bumped whenever the schema changes
/// incompatibly; on first use a mismatched index is discarded and rebuilt.
const INDEX_VERSION: u32 = 2;
const VERSION_FILE: &str = "version";
const MANIFEST_FILE: &str = "manifest.json";
const MAX_PROSE_CHARS: usize = 1_800;
const SNIPPET_CHARS: usize = 160;
/// Compact the index once more segments than this accumulate. Matches tantivy's
/// default `LogMergePolicy::min_num_segments`; the explicit compaction keeps
/// single-page commits from leaving the index permanently fragmented.
const MAX_SEGMENTS_BEFORE_COMPACTION: usize = 8;

/// How long to wait for the index directory's writer lock before giving up.
///
/// Tantivy's writer lock is a `flock` on `.tantivy-writer.lock` inside the
/// index directory, taken non-blockingly: the first `LockBusy` is final.
/// `flock` belongs to the open file description, and `fork()` duplicates that
/// description into the child — `FD_CLOEXEC` only helps once the child execs.
/// A forked child that has not exec'd (or has not closed the inherited
/// descriptor) therefore keeps the lock held after this process's writer was
/// dropped, and the very next `Index::writer` call answers `LockBusy` although
/// no writer is live. Under `cargo test`, whose suite forks in other modules,
/// that window is reached routinely.
///
/// The lock is an observable state, so it is waited for with a bound long
/// enough for a forked child to exec or close the descriptor, and short enough
/// to report a real conflict rather than hang.
const WRITER_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const WRITER_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Open the index writer, waiting a bounded time for the writer lock.
///
/// The error of a still-busy lock carries the wait duration, so "something
/// else holds the index" stays distinguishable from "the write itself failed".
fn index_writer(index: &Index) -> Result<IndexWriter> {
    let started = Instant::now();
    loop {
        match index.writer(50_000_000) {
            Ok(writer) => return Ok(writer),
            Err(error) if writer_lock_busy(&error) && started.elapsed() < WRITER_LOCK_TIMEOUT => {
                thread::sleep(WRITER_LOCK_POLL_INTERVAL);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "the documentation index writer lock stayed busy for {} ms, \
                         so no writer became available",
                        started.elapsed().as_millis()
                    )
                });
            }
        }
    }
}

/// Whether the error is tantivy answering that the writer lock is held.
fn writer_lock_busy(error: &tantivy::TantivyError) -> bool {
    matches!(
        error,
        tantivy::TantivyError::LockFailure(tantivy::directory::error::LockError::LockBusy, _)
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContentHit {
    pub url: String,
    pub outline_path: String,
    pub heading_path: String,
    pub kind: String,
    pub language: String,
    pub snippet: String,
    pub score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncSummary {
    pub downloaded: usize,
    pub reused: usize,
    pub indexed: usize,
    pub missing: usize,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncProgress {
    Catalog,
    Pages { completed: usize, total: usize },
    Index { completed: usize, total: usize },
    Compacting,
}

#[derive(Clone)]
struct Fields {
    url: Field,
    outline_path: Field,
    heading_path: Field,
    kind: Field,
    language: Field,
    body: Field,
    body_code: Field,
    ordinal: Field,
}

enum LoadedPage {
    Unchanged { hash: String },
    Body { body: String, downloaded: bool },
}

pub struct DocumentStore {
    root: PathBuf,
}

impl DocumentStore {
    pub fn discover() -> Result<Self> {
        Ok(Self::new(crate::paths::discover()?.data.join("docs")))
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn page_path(&self, url: &str) -> PathBuf {
        let hash = url_hash(url);
        self.root
            .join("pages")
            .join(&hash[..2])
            .join(format!("{hash}.md.gz"))
    }

    /// Read and decompress a cached page, `Ok(None)` when it is absent.
    pub fn read_page(&self, url: &str) -> Result<Option<String>> {
        read_gz(&self.page_path(url))
    }

    /// Compress and store a page body in the cache.
    pub fn store_page(&self, url: &str, body: &str) -> Result<()> {
        let path = self.page_path(url);
        let parent = path.parent().expect("page path always has a parent");
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder
            .write_all(body.as_bytes())
            .context("failed to compress page")?;
        let compressed = encoder.finish().context("failed to compress page")?;
        let temporary = path.with_extension("gz.tmp");
        fs::write(&temporary, compressed)
            .with_context(|| format!("failed to write page {}", temporary.display()))?;
        fs::rename(&temporary, &path)
            .with_context(|| format!("failed to install page {}", path.display()))
    }

    pub fn store_and_index(&self, url: &str, body: &str) -> Result<()> {
        let _lock = self.lock_index()?;
        self.mark_dirty()?;
        self.store_page(url, body)?;
        self.update_index(|writer, fields| {
            writer.delete_term(Term::from_field_text(fields.url, url));
            add_page_documents(writer, fields, url, body)
        })?;
        if let Some(mut manifest) = read_manifest(&self.index_path())? {
            manifest.insert(url.to_owned(), content_hash(body));
            write_manifest(&self.index_path(), &manifest)?;
        }
        self.clear_dirty()
    }

    fn ensure_index(&self, tree: &DocTree) -> Result<()> {
        self.prepare_index(tree, || ())
    }

    pub(crate) fn prepare_index<T>(
        &self,
        tree: &DocTree,
        progress: impl FnOnce() -> T,
    ) -> Result<()> {
        if !self.is_dirty() && !self.index_stale() {
            return Ok(());
        }
        let _progress = progress();
        let _lock = self.lock_index()?;
        if self.is_dirty() || self.index_stale() {
            self.rebuild_locked(tree)?;
        }
        Ok(())
    }

    fn rebuild_locked(&self, tree: &DocTree) -> Result<usize> {
        self.mark_dirty()?;
        let build_path = self.build_index_path();
        remove_directory(&build_path)?;
        let (index, fields) = create_index(&build_path)?;
        let mut writer = index_writer(&index)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let mut indexed = 0;
        let mut manifest = BTreeMap::new();
        for page in tree.pages() {
            if let Some(body) = self.read_page(&page.url)? {
                add_page_documents(&mut writer, &fields, &page.url, &body)?;
                manifest.insert(page.url, content_hash(&body));
                indexed += 1;
            }
        }
        commit_and_compact(&index, writer)?;
        write_manifest(&build_path, &manifest)?;
        self.install_built_index()?;
        self.clear_dirty()?;
        Ok(indexed)
    }

    fn sync_content_with(
        &self,
        tree: &DocTree,
        verbose: bool,
        concurrency: usize,
        force: bool,
        report: &mut dyn FnMut(SyncProgress),
        download: PageDownloader<'_>,
    ) -> Result<SyncSummary> {
        let previous =
            if force || self.index_stale() || Index::open_in_dir(self.index_path()).is_err() {
                None
            } else {
                read_manifest(&self.index_path())?
            };
        self.mark_dirty()?;
        remove_legacy_pages(&self.root.join("pages"))?;
        remove_directory(&self.root.join(LEGACY_INDEX_DIR))?;
        let mut urls = tree
            .pages()
            .into_iter()
            .map(|page| page.url)
            .collect::<Vec<_>>();
        urls.sort();
        urls.dedup();
        prune_cached_pages(&self.root.join("pages"), &urls)?;
        let build_path = self.build_index_path();
        remove_directory(&build_path)?;
        let mut full_builder = if previous.is_none() {
            let (index, fields) = create_index(&build_path)?;
            let writer = index_writer(&index)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            Some((index, fields, writer))
        } else {
            None
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(concurrency)
            .build()
            .context("failed to create documentation download pool")?;
        let (sender, receiver) = mpsc::sync_channel(concurrency.saturating_mul(2));
        let mut downloaded = 0usize;
        let mut reused = 0usize;
        let mut missing = 0usize;
        let mut failures = Vec::new();
        let mut manifest = BTreeMap::new();
        let mut changed = Vec::new();
        let total = urls.len();
        let mut completed = 0usize;
        let previous_ref = previous.as_ref();
        report(SyncProgress::Pages { completed, total });
        thread::scope(|scope| -> Result<()> {
            scope.spawn(move || {
                pool.install(|| {
                    urls.par_iter().for_each_with(sender, |sender, url| {
                        let known_hash = previous_ref
                            .and_then(|manifest| manifest.get(url))
                            .map(String::as_str);
                        let result =
                            self.load_or_download(url, verbose, force, known_hash, download);
                        let _ = sender.send((url.clone(), result));
                    });
                });
            });
            for (url, result) in receiver {
                completed += 1;
                match result {
                    Ok(LoadedPage::Unchanged { hash }) => {
                        reused += 1;
                        manifest.insert(url, hash);
                    }
                    Ok(LoadedPage::Body {
                        body,
                        downloaded: was_downloaded,
                    }) => {
                        if was_downloaded {
                            downloaded += 1;
                        } else {
                            reused += 1;
                        }
                        collect_page(
                            &url,
                            body,
                            previous_ref,
                            &mut manifest,
                            &mut changed,
                            &mut full_builder,
                        )?;
                    }
                    Err(error) if index::fetch::is_not_found(&error) => missing += 1,
                    Err(error) => failures.push(format!("{error:#}")),
                }
                report(SyncProgress::Pages { completed, total });
            }
            Ok(())
        })?;
        let indexed = downloaded + reused;
        if !failures.is_empty() {
            if let Some((_, _, mut writer)) = full_builder {
                writer.rollback()?;
                writer.wait_merging_threads()?;
            }
            remove_directory(&build_path)?;
            bail!(
                "failed to download {} documentation pages:\n{}",
                failures.len(),
                failures.join("\n")
            );
        }
        let mut added = 0usize;
        let mut updated = 0usize;
        let mut removed = 0usize;
        if let Some((index, _, writer)) = full_builder {
            added = manifest.len();
            report(SyncProgress::Compacting);
            commit_and_compact(&index, writer)?;
            write_manifest(&build_path, &manifest)?;
            self.install_built_index()?;
        } else if let Some(previous) = previous {
            let deleted = previous
                .keys()
                .filter(|url| !manifest.contains_key(*url))
                .cloned()
                .collect::<Vec<_>>();
            removed = deleted.len();
            for (url, _) in &changed {
                if previous.contains_key(url) {
                    updated += 1;
                } else {
                    added += 1;
                }
            }
            let total = deleted.len() + changed.len();
            report(SyncProgress::Index {
                completed: 0,
                total,
            });
            if total > 0 {
                let mut completed = 0usize;
                self.update_index(|writer, fields| {
                    for url in &deleted {
                        writer.delete_term(Term::from_field_text(fields.url, url));
                        completed += 1;
                        report(SyncProgress::Index { completed, total });
                    }
                    for (url, body) in &changed {
                        writer.delete_term(Term::from_field_text(fields.url, url));
                        add_page_documents(writer, fields, url, body)?;
                        completed += 1;
                        report(SyncProgress::Index { completed, total });
                    }
                    Ok(())
                })?;
            }
            write_manifest(&self.index_path(), &manifest)?;
        }
        self.clear_dirty()?;
        Ok(SyncSummary {
            downloaded,
            reused,
            indexed,
            missing,
            added,
            updated,
            removed,
        })
    }

    fn load_or_download(
        &self,
        url: &str,
        verbose: bool,
        force: bool,
        known_hash: Option<&str>,
        download: PageDownloader<'_>,
    ) -> Result<LoadedPage> {
        if !force
            && let Some(hash) = known_hash
            && self.page_path(url).is_file()
        {
            return Ok(LoadedPage::Unchanged {
                hash: hash.to_owned(),
            });
        }
        if !force && let Some(body) = self.read_page(url)? {
            return Ok(LoadedPage::Body {
                body,
                downloaded: false,
            });
        }
        let body = download(url, verbose).with_context(|| format!("failed to download {url}"))?;
        self.store_page(url, &body)?;
        Ok(LoadedPage::Body {
            body,
            downloaded: true,
        })
    }

    pub fn search(
        &self,
        tree: &DocTree,
        query: &str,
        limit: usize,
        kind: Option<&str>,
    ) -> Result<Vec<ContentHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.ensure_index(tree)?;
        let (index, fields) = self.open_or_create_index()?;
        let normalized = normalize_query(query);
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        // Queries are assembled by hand because QueryParser represents
        // multi-token input as a phrase, which requires position postings this
        // index deliberately does not keep. The assembled boolean has the same
        // shape: every ngram term of a token must occur in one field, and every
        // token must match.
        let parsed = content_query(index.tokenizers(), &fields, &normalized)?;
        let parsed: Box<dyn Query> = match kind {
            Some(kind) => Box::new(BooleanQuery::new(vec![
                (Occur::Must, parsed),
                (
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(fields.kind, kind),
                        IndexRecordOption::Basic,
                    )),
                ),
            ])),
            None => parsed,
        };
        let reader: IndexReader = index.reader()?;
        let searcher = reader.searcher();
        // Bigram conjunctions can admit a candidate whose grams occur in a
        // different order. Over-fetch cheaply from the index, then verify the
        // original tokens against the reconstructed heading/body text. If
        // false candidates fill that window, expand it until enough verified
        // hits are found or every candidate has been inspected.
        let maximum_candidates = searcher.num_docs() as usize;
        if maximum_candidates == 0 {
            return Ok(Vec::new());
        }
        let mut candidate_limit = limit.saturating_mul(8).max(limit).min(maximum_candidates);
        let mut candidate_offset = 0usize;
        // Hits point back at the `pages/` cache through a (kind, outline path,
        // ordinal) locator, so snippets are reconstructed from the cached page
        // instead of a stored copy inside the index. Prose snippets get catalog
        // links rewritten to `hapx://<id>` before windowing, so a complete link
        // usually survives truncation; code bodies stay raw (their URLs are
        // literal code).
        let pages = crate::doc::page_urls(tree);
        let mut section_cache: HashMap<String, Option<Vec<outline::SearchSection>>> =
            HashMap::new();
        let mut hits = Vec::new();
        loop {
            let top = searcher.search(
                &*parsed,
                &TopDocs::with_limit(candidate_limit)
                    .and_offset(candidate_offset)
                    .order_by_score(),
            )?;
            let returned = top.len();
            let exhausted = returned < candidate_limit
                || candidate_offset.saturating_add(returned) >= maximum_candidates;
            for (score, address) in top {
                let document: TantivyDocument = searcher.doc(address)?;
                let url = text_value(&document, fields.url);
                if !section_cache.contains_key(&url) {
                    let sections = self
                        .read_page(&url)?
                        .map(|body| outline::search_sections(&body));
                    section_cache.insert(url.clone(), sections);
                }
                let outline_path = text_value(&document, fields.outline_path);
                let kind = text_value(&document, fields.kind);
                let ordinal = u64_value(&document, fields.ordinal) as usize;
                let chunk = section_cache
                    .get(&url)
                    .and_then(Option::as_ref)
                    .and_then(|sections| indexed_chunk(sections, &outline_path, &kind, ordinal));
                let heading_path = text_value(&document, fields.heading_path);
                let language = text_value(&document, fields.language);
                if !content_matches(&heading_path, &language, chunk.as_deref(), &normalized) {
                    continue;
                }
                let snippet_text = chunk.map(|chunk| {
                    if kind == "prose" {
                        crate::doc::rewrite_doc_links(&chunk, &pages)
                    } else {
                        chunk
                    }
                });
                hits.push(ContentHit {
                    url,
                    outline_path,
                    heading_path,
                    kind,
                    language,
                    snippet: snippet(&snippet_text.unwrap_or_default(), query),
                    score,
                });
                if hits.len() == limit {
                    break;
                }
            }
            if hits.len() == limit || exhausted {
                return Ok(hits);
            }
            candidate_offset += returned;
            candidate_limit = candidate_limit
                .saturating_mul(2)
                .min(maximum_candidates - candidate_offset);
        }
    }

    fn index_path(&self) -> PathBuf {
        self.root.join(INDEX_DIR)
    }

    fn build_index_path(&self) -> PathBuf {
        self.root.join(INDEX_BUILD_DIR)
    }

    fn backup_index_path(&self) -> PathBuf {
        self.root.join(INDEX_BACKUP_DIR)
    }

    fn dirty_path(&self) -> PathBuf {
        self.root.join(".dirty")
    }

    /// Whether the on-disk index is missing or was built by an incompatible
    /// schema version, and therefore must be rebuilt from the page cache.
    fn index_stale(&self) -> bool {
        stored_version(&self.index_path()) != Some(INDEX_VERSION)
    }

    fn is_dirty(&self) -> bool {
        self.dirty_path().exists()
    }

    fn mark_dirty(&self) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("failed to create {}", self.root.display()))?;
        fs::write(self.dirty_path(), b"")?;
        Ok(())
    }

    fn clear_dirty(&self) -> Result<()> {
        match fs::remove_file(self.dirty_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Open the index and apply `mutate` through an exclusive writer, keeping
    /// the dirty marker until the commit succeeds.
    fn update_index(
        &self,
        mutate: impl FnOnce(&mut IndexWriter, &Fields) -> Result<()>,
    ) -> Result<()> {
        let (index, fields) = self.open_or_create_index()?;
        let mut writer = index_writer(&index)?;
        compact_segments(&index, &mut writer)?;
        mutate(&mut writer, &fields)?;
        writer.commit()?;
        writer.wait_merging_threads()?;
        Ok(())
    }

    fn lock_index(&self) -> Result<fs::File> {
        lock_file(&self.root.join(INDEX_LOCK_FILE))
    }

    fn install_built_index(&self) -> Result<()> {
        let current = self.index_path();
        let built = self.build_index_path();
        let backup = self.backup_index_path();
        remove_directory(&backup)?;
        if current.exists() {
            fs::rename(&current, &backup)
                .with_context(|| format!("failed to stage {}", current.display()))?;
        }
        if let Err(error) = fs::rename(&built, &current) {
            if backup.exists() {
                let _ = fs::rename(&backup, &current);
            }
            return Err(error).with_context(|| format!("failed to install {}", current.display()));
        }
        remove_directory(&backup)
    }

    fn open_or_create_index(&self) -> Result<(Index, Fields)> {
        let path = self.index_path();
        discard_stale_index(&path)?;
        open_or_create_index(&path)
    }
}

/// Synchronize the remote catalog, page bodies, and search index against that exact
/// snapshot while holding the documentation-store lock for the whole operation.
pub fn sync_content(
    verbose: bool,
    concurrency: usize,
    force: bool,
    report: &mut dyn FnMut(SyncProgress),
    download: index::fetch::TextFetcher<'_>,
) -> Result<(usize, SyncSummary)> {
    let store = DocumentStore::discover()?;
    let catalog = catalog_path()?;
    sync_content_with_sources(
        &store,
        &catalog,
        SyncRequest {
            verbose,
            concurrency,
            force,
        },
        report,
        download,
        download,
    )
}

/// One content-sync request: what to sync and how, independent of where the
/// bytes come from.
#[derive(Debug, Clone, Copy)]
struct SyncRequest {
    verbose: bool,
    concurrency: usize,
    /// `--force`: re-download every page and rebuild the index from scratch.
    /// It reaches only the body and index stage, never the catalog build.
    force: bool,
}

/// [`sync_content`] with both network seams injected: the catalog index fetcher
/// and the page downloader, plus the store and catalog path they act on.
///
/// The catalog is built, validated and installed first; only then are bodies
/// downloaded and the index rebuilt, so a catalog failure returns before any
/// page is downloaded.
fn sync_content_with_sources(
    store: &DocumentStore,
    catalog: &Path,
    request: SyncRequest,
    report: &mut dyn FnMut(SyncProgress),
    fetch_index: index::fetch::TextFetcher<'_>,
    download: PageDownloader<'_>,
) -> Result<(usize, SyncSummary)> {
    let _lock = store.lock_index()?;
    report(SyncProgress::Catalog);
    let (categories, tree) = update_catalog_with(catalog, request.verbose, fetch_index)?;
    let summary = store.sync_content_with(
        &tree,
        request.verbose,
        request.concurrency,
        request.force,
        report,
        download,
    )?;
    Ok((categories, summary))
}

pub fn catalog_path() -> Result<PathBuf> {
    Ok(crate::paths::discover()?.data.join("docs/catalog.json"))
}

pub fn load_or_sync_catalog(
    verbose: bool,
    fetch: index::fetch::TextFetcher<'_>,
    on_sync: impl FnOnce(),
) -> Result<DocTree> {
    load_or_sync_catalog_with(&catalog_path()?, verbose, fetch, on_sync)
}

fn load_or_sync_catalog_with(
    catalog: &Path,
    verbose: bool,
    fetch: index::fetch::TextFetcher<'_>,
    on_sync: impl FnOnce(),
) -> Result<DocTree> {
    if let Some(tree) = DocTree::load_cached(catalog)? {
        return Ok(tree);
    }

    let _lock = lock_file(&catalog.with_file_name(CATALOG_LOCK_FILE))?;
    // Another process may have finished the first sync while we waited.
    if let Some(tree) = DocTree::load_cached(catalog)? {
        return Ok(tree);
    }

    on_sync();
    let (_, tree) = install_catalog(catalog, verbose, fetch)
        .context("failed to sync the documentation catalog. Retry with 'hapx doc sync catalog'")?;
    Ok(tree)
}

pub fn update_catalog(verbose: bool, fetch: index::fetch::TextFetcher<'_>) -> Result<usize> {
    let (categories, _) = update_catalog_with(&catalog_path()?, verbose, fetch)?;
    Ok(categories)
}

fn update_catalog_with(
    catalog: &Path,
    verbose: bool,
    fetch_index: index::fetch::TextFetcher<'_>,
) -> Result<(usize, DocTree)> {
    let _lock = lock_file(&catalog.with_file_name(CATALOG_LOCK_FILE))?;
    install_catalog(catalog, verbose, fetch_index)
}

fn lock_file(path: &Path) -> Result<fs::File> {
    let directory = path
        .parent()
        .context("documentation lock has no parent directory")?;
    fs::create_dir_all(directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    lock.lock_exclusive()
        .with_context(|| format!("failed to lock {}", path.display()))?;
    Ok(lock)
}

/// Build the catalog from the upstream indexes and install it at `catalog`.
///
/// The build writes a staging sibling of `catalog` and replaces `catalog` only
/// after the result parses into a usable [`DocTree`]. Any failure removes the
/// staging file and leaves the installed catalog, the page cache and the search
/// index exactly as they were.
fn install_catalog(
    catalog: &Path,
    verbose: bool,
    fetch_index: index::fetch::TextFetcher<'_>,
) -> Result<(usize, DocTree)> {
    let staging = catalog.with_extension("json.tmp");
    // A staging file from an interrupted run must not decide this one.
    let _ = fs::remove_file(&staging);
    let result = build_catalog(&staging, catalog, verbose, fetch_index);
    if result.is_err() {
        // This run's temporary artifact never survives its own failure.
        let _ = fs::remove_file(&staging);
    }
    result
}

fn build_catalog(
    staging: &Path,
    catalog: &Path,
    verbose: bool,
    fetch_index: index::fetch::TextFetcher<'_>,
) -> Result<(usize, DocTree)> {
    let count = index::sync_with(staging, None, verbose, fetch_index)?;
    let source = fs::read_to_string(staging)?;
    let tree =
        DocTree::from_json(&source).context("downloaded documentation catalog is invalid")?;
    fs::rename(staging, catalog)
        .with_context(|| format!("failed to install catalog at {}", catalog.display()))?;
    Ok((count, tree))
}

fn url_hash(url: &str) -> String {
    format!("{:x}", Sha256::digest(url.as_bytes()))
}

fn content_hash(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

/// Read and decompress a gzipped page file, `Ok(None)` when it does not exist.
fn read_gz(path: &Path) -> Result<Option<String>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read page {}", path.display()));
        }
    };
    let mut decoder = GzDecoder::new(&bytes[..]);
    let mut text = String::new();
    decoder
        .read_to_string(&mut text)
        .with_context(|| format!("failed to decompress page {}", path.display()))?;
    Ok(Some(text))
}

fn open_or_create_index(path: &Path) -> Result<(Index, Fields)> {
    fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))?;
    let index = if path.join("meta.json").exists() {
        Index::open_in_dir(path)?
    } else {
        Index::create_in_dir(path, schema())?
    };
    fs::write(path.join(VERSION_FILE), format!("{INDEX_VERSION}\n"))
        .with_context(|| format!("failed to write index version in {}", path.display()))?;
    register_tokenizer(&index)?;
    let fields = fields(&index.schema())?;
    Ok((index, fields))
}

fn create_index(path: &Path) -> Result<(Index, Fields)> {
    remove_directory(path)?;
    open_or_create_index(path)
}

fn read_manifest(path: &Path) -> Result<Option<BTreeMap<String, String>>> {
    let manifest = path.join(MANIFEST_FILE);
    let source = match fs::read_to_string(&manifest) {
        Ok(source) => source,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", manifest.display()));
        }
    };
    Ok(serde_json::from_str(&source).ok())
}

fn write_manifest(path: &Path, manifest: &BTreeMap<String, String>) -> Result<()> {
    let destination = path.join(MANIFEST_FILE);
    let temporary = path.join(format!("{MANIFEST_FILE}.tmp"));
    let json = serde_json::to_vec(manifest).context("failed to serialize index manifest")?;
    fs::write(&temporary, json)
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    fs::rename(&temporary, &destination)
        .with_context(|| format!("failed to install {}", destination.display()))
}

fn collect_page(
    url: &str,
    body: String,
    previous: Option<&BTreeMap<String, String>>,
    manifest: &mut BTreeMap<String, String>,
    changed: &mut Vec<(String, String)>,
    full_builder: &mut Option<(Index, Fields, IndexWriter)>,
) -> Result<()> {
    let hash = content_hash(&body);
    manifest.insert(url.to_owned(), hash.clone());
    if let Some((_, fields, writer)) = full_builder {
        add_page_documents(writer, fields, url, &body)?;
    } else if previous.and_then(|entries| entries.get(url)) != Some(&hash) {
        changed.push((url.to_owned(), body));
    }
    Ok(())
}

fn remove_directory(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn remove_legacy_pages(pages: &Path) -> Result<()> {
    let shards = match fs::read_dir(pages) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read legacy pages in {}", pages.display()));
        }
    };
    for shard in shards {
        let shard = shard?.path();
        if !shard.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&shard)
            .with_context(|| format!("failed to read legacy pages in {}", shard.display()))?
        {
            let path = entry?.path();
            if path.extension().is_some_and(|extension| extension == "md") {
                fs::remove_file(&path)
                    .with_context(|| format!("failed to remove legacy page {}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn prune_cached_pages(pages: &Path, urls: &[String]) -> Result<()> {
    let expected = urls
        .iter()
        .map(|url| format!("{}.md.gz", url_hash(url)))
        .collect::<HashSet<_>>();
    let shards = match fs::read_dir(pages) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read cached pages in {}", pages.display()));
        }
    };
    for shard in shards {
        let shard = shard?.path();
        if !shard.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&shard)
            .with_context(|| format!("failed to read cached pages in {}", shard.display()))?
        {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.ends_with(".md.gz") && !expected.contains(name) {
                fs::remove_file(&path)
                    .with_context(|| format!("failed to prune cached page {}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// Finish a bulk build as one compact segment. Disabling automatic merges while
/// documents are added avoids competing background merges and makes the final
/// on-disk shape deterministic.
fn commit_and_compact(index: &Index, mut writer: IndexWriter) -> Result<()> {
    writer.commit()?;
    let segments = index.searchable_segment_ids()?;
    if segments.len() > 1 {
        writer
            .merge(&segments)
            .wait()
            .with_context(|| format!("failed to merge {} index segments", segments.len()))?;
    }
    writer.wait_merging_threads()?;
    Ok(())
}

fn schema() -> Schema {
    // Postings carry frequencies only: searches are term conjunctions that
    // never consult positions, so the position file would be pure disk waste.
    let indexed = TextOptions::default().set_stored().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    // Prose chunk bodies are indexed with the ngram tokenizer but not stored:
    // hits relocate their text in the `pages/` cache through a (kind, outline
    // path, ordinal) locator, so the index keeps no full copy of the source.
    let indexed_only = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    // Code bodies use a word-level tokenizer: identifiers are dictionary words,
    // so expanding them into ngrams would blow up postings for little gain.
    let code_indexed = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER_CODE)
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let raw_stored = TextOptions::default().set_stored().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_fieldnorms(false)
            .set_index_option(IndexRecordOption::Basic),
    );
    let language = TextOptions::default().set_stored().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER_CODE)
            .set_fieldnorms(false)
            .set_index_option(IndexRecordOption::Basic),
    );
    let mut builder = Schema::builder();
    builder.add_text_field("url", raw_stored.clone());
    builder.add_text_field("outline_path", STORED);
    builder.add_text_field("heading_path", indexed.clone());
    builder.add_text_field("kind", raw_stored);
    builder.add_text_field("language", language);
    builder.add_text_field("body", indexed_only);
    builder.add_text_field("body_code", code_indexed);
    builder.add_u64_field("ordinal", STORED);
    builder.build()
}

fn fields(schema: &Schema) -> Result<Fields> {
    Ok(Fields {
        url: schema.get_field("url")?,
        outline_path: schema.get_field("outline_path")?,
        heading_path: schema.get_field("heading_path")?,
        kind: schema.get_field("kind")?,
        language: schema.get_field("language")?,
        body: schema.get_field("body")?,
        body_code: schema.get_field("body_code")?,
        ordinal: schema.get_field("ordinal")?,
    })
}

fn register_tokenizer(index: &Index) -> Result<()> {
    let ngram = TextAnalyzer::builder(NgramTokenizer::all_ngrams(2, 2)?)
        .filter(LowerCaser)
        .build();
    index.tokenizers().register(TOKENIZER, ngram);
    let word = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .build();
    index.tokenizers().register(TOKENIZER_CODE, word);
    Ok(())
}

/// The schema format version recorded on disk, `None` when absent.
fn stored_version(path: &Path) -> Option<u32> {
    fs::read_to_string(path.join(VERSION_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Discard the index directory when it is missing, or was written by an
/// incompatible schema version, so it is rebuilt from the page cache on the
/// next use rather than opened with the wrong field set.
fn discard_stale_index(path: &Path) -> Result<()> {
    if stored_version(path) == Some(INDEX_VERSION) {
        return Ok(());
    }
    if path.exists() {
        fs::remove_dir_all(path)
            .with_context(|| format!("failed to discard stale index {}", path.display()))?;
    }
    Ok(())
}

/// Merge all committed segments into a single one once more than
/// `MAX_SEGMENTS_BEFORE_COMPACTION` segments have accumulated, so per-page
/// incremental commits do not leave the index fragmented into many tiny
/// segments. Runs before the new page is buffered: a failing merge aborts the
/// whole write, so callers never observe an error after a successful commit.
fn compact_segments(index: &Index, writer: &mut IndexWriter) -> Result<()> {
    let segment_ids = index.searchable_segment_ids()?;
    if segment_ids.len() > MAX_SEGMENTS_BEFORE_COMPACTION {
        writer
            .merge(&segment_ids)
            .wait()
            .with_context(|| format!("failed to merge {} index segments", segment_ids.len()))?;
    }
    Ok(())
}

fn add_page_documents(
    writer: &mut IndexWriter,
    fields: &Fields,
    url: &str,
    body: &str,
) -> Result<()> {
    for section in outline::search_sections(body) {
        for (ordinal, prose) in prose_chunks(&section.prose).into_iter().enumerate() {
            writer.add_document(doc!(
                fields.url => url,
                fields.outline_path => section.outline_path.clone(),
                fields.heading_path => section.heading_path.clone(),
                fields.kind => "prose",
                fields.language => "",
                fields.body => prose,
                fields.body_code => "",
                fields.ordinal => ordinal as u64,
            ))?;
        }
        for (ordinal, block) in section.code_blocks.iter().enumerate() {
            writer.add_document(doc!(
                fields.url => url,
                fields.outline_path => section.outline_path.clone(),
                fields.heading_path => section.heading_path.clone(),
                fields.kind => "code",
                fields.language => block.language,
                fields.body => "",
                fields.body_code => block.code,
                fields.ordinal => ordinal as u64,
            ))?;
        }
    }
    Ok(())
}

fn indexed_chunk(
    sections: &[outline::SearchSection],
    outline_path: &str,
    kind: &str,
    ordinal: usize,
) -> Option<String> {
    let section = sections
        .iter()
        .find(|section| section.outline_path == outline_path)?;
    if kind == "code" {
        section
            .code_blocks
            .get(ordinal)
            .map(|block| block.code.clone())
    } else {
        prose_chunks(&section.prose).into_iter().nth(ordinal)
    }
}

fn content_matches(heading: &str, language: &str, body: Option<&str>, query: &str) -> bool {
    let heading = heading.to_lowercase();
    let language = language.to_lowercase();
    let body = body.unwrap_or_default().to_lowercase();
    query
        .split_whitespace()
        .all(|term| heading.contains(term) || language.contains(term) || body.contains(term))
}

fn text_value(document: &TantivyDocument, field: Field) -> String {
    document
        .get_first(field)
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn u64_value(document: &TantivyDocument, field: Field) -> u64 {
    document
        .get_first(field)
        .and_then(|value| value.as_u64())
        .unwrap_or_default()
}

fn normalize_query(query: &str) -> String {
    query
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || character == '_' {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the query matching every term of every whitespace token.
///
/// QueryParser is unusable here because it turns multi-token input into a
/// phrase query, which needs position postings (dropped to shrink the index).
/// Each token instead expands through each field's tokenizer into its terms
/// (ngrams for headings and prose, whole words for code); a document matches
/// when all of a token's terms occur inside one of the searched fields (fields
/// ORed, respecting their boosts) and every token matches. The language field
/// uses the same lower-cased word tokenizer as code.
fn content_query(
    tokenizers: &TokenizerManager,
    fields: &Fields,
    normalized: &str,
) -> Result<Box<dyn Query>> {
    let mut tokens: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    for token in normalized.split_whitespace() {
        let language_terms = token_terms(tokenizers, fields.language, TOKENIZER_CODE, token)?;
        let mut fields_any: Vec<(Occur, Box<dyn Query>)> = language_terms
            .into_iter()
            .map(|term| {
                (
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                        1.5,
                    )) as Box<dyn Query>,
                )
            })
            .collect();
        for (field, tokenizer, boost) in [
            (fields.heading_path, TOKENIZER, 2.0),
            (fields.body, TOKENIZER, 1.0),
            (fields.body_code, TOKENIZER_CODE, 1.0),
        ] {
            let terms = token_terms(tokenizers, field, tokenizer, token)?;
            if terms.is_empty() {
                continue;
            }
            let all = BooleanQuery::new(
                terms
                    .into_iter()
                    .map(|term| {
                        (
                            Occur::Must,
                            Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
                                as Box<dyn Query>,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            fields_any.push((
                Occur::Should,
                Box::new(BoostQuery::new(Box::new(all), boost)),
            ));
        }
        tokens.push((Occur::Must, Box::new(BooleanQuery::new(fields_any))));
    }
    Ok(Box::new(BooleanQuery::new(tokens)))
}

/// Tokenize one query token into the terms the index writes for `field` with
/// the given tokenizer, so query terms and index terms never drift apart.
fn token_terms(
    tokenizers: &TokenizerManager,
    field: Field,
    tokenizer: &str,
    token: &str,
) -> Result<Vec<Term>> {
    let mut analyzer = tokenizers
        .get(tokenizer)
        .context("documentation index tokenizer is not registered")?;
    let mut terms = Vec::new();
    let mut stream = analyzer.token_stream(token);
    stream.process(&mut |token| terms.push(Term::from_field_text(field, &token.text)));
    Ok(terms)
}

fn snippet(body: &str, query: &str) -> String {
    let matched = normalize_query(query)
        .split_whitespace()
        .filter_map(|term| find_term(body, term))
        .min()
        .unwrap_or(0);
    let start = body[..matched]
        .char_indices()
        .rev()
        .nth(39)
        .map_or(0, |(position, _)| position);
    let remainder = &body[start..];
    let truncated = remainder.chars().count() > SNIPPET_CHARS;
    let text = remainder.chars().take(SNIPPET_CHARS).collect::<String>();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match (start > 0, truncated) {
        (true, true) => format!("…{text}…"),
        (true, false) => format!("…{text}"),
        (false, true) => format!("{text}…"),
        (false, false) => text,
    }
}

fn find_term(body: &str, term: &str) -> Option<usize> {
    body.find(term).or_else(|| {
        body.char_indices().find_map(|(start, _)| {
            let end = start.checked_add(term.len())?;
            body.get(start..end)
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(term))
                .then_some(start)
        })
    })
}

fn prose_chunks(prose: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0;
    for block in prose.split("\n\n").filter(|block| !block.trim().is_empty()) {
        let block_chars = block.chars().count();
        if block_chars > MAX_PROSE_CHARS {
            push_chunk(&mut chunks, &mut current, &mut current_chars);
            let mut long = String::new();
            let mut long_chars = 0;
            for character in block.chars() {
                long.push(character);
                long_chars += 1;
                if long_chars == MAX_PROSE_CHARS {
                    chunks.push(std::mem::take(&mut long));
                    long_chars = 0;
                }
            }
            if !long.is_empty() {
                chunks.push(long);
            }
            continue;
        }
        let separator_chars = usize::from(!current.is_empty()) * 2;
        if current_chars + separator_chars + block_chars > MAX_PROSE_CHARS {
            push_chunk(&mut chunks, &mut current, &mut current_chars);
        }
        if !current.is_empty() {
            current.push_str("\n\n");
            current_chars += 2;
        }
        current.push_str(block);
        current_chars += block_chars;
    }
    push_chunk(&mut chunks, &mut current, &mut current_chars);
    chunks
}

fn push_chunk(chunks: &mut Vec<String>, current: &mut String, current_chars: &mut usize) {
    if !current.is_empty() {
        chunks.push(std::mem::take(current));
        *current_chars = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> DocTree {
        DocTree::from_json(
            r#"{"ub":"","c":[{"s":"test","t":"测试","r":{"n":"测试","k":[{"n":"安装","u":"https://example.com/install.md","d":"说明"}]}}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn recovery_progress_is_scoped_to_recovery_and_cleared_on_errors() {
        struct Guard<'a>(&'a std::cell::Cell<bool>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let active = std::cell::Cell::new(false);
        let progress = || {
            active.set(true);
            Guard(&active)
        };
        store.prepare_index(&tree(), progress).unwrap();
        assert!(!active.get());
        store
            .prepare_index(&tree(), || panic!("clean index needs no progress"))
            .unwrap();

        store.mark_dirty().unwrap();
        fs::write(store.build_index_path(), b"blocked").unwrap();
        assert!(store.prepare_index(&tree(), progress).is_err());
        assert!(!active.get());
        assert!(store.is_dirty());
    }

    /// The lock descriptor must never survive an `exec`: a child that inherited it
    /// would keep `flock` held and turn the next `lock_index` into a silent hang.
    /// `lock_index` relies on the standard library's close-on-exec default, so pin
    /// that contract here.
    #[cfg(unix)]
    #[test]
    fn the_index_lock_descriptor_is_close_on_exec() {
        use std::os::fd::AsRawFd as _;

        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let lock = store.lock_index().unwrap();

        // SAFETY: `F_GETFD` only reads the descriptor flags of an open file.
        let flags = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "failed to read the index lock descriptor flags");
        assert!(
            flags & libc::FD_CLOEXEC != 0,
            ".index.lock must be opened close-on-exec, or an exec'd child would keep the index locked"
        );
    }

    #[test]
    fn page_paths_are_stable_sharded_hashes() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let path = store.page_path("https://example.com/a.md");
        let file = path.file_name().unwrap().to_string_lossy();
        assert_eq!(path.parent().unwrap().file_name().unwrap(), &file[..2]);
        assert!(file.ends_with(".md.gz"));
    }

    #[test]
    fn pages_are_stored_compressed() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let url = "https://example.com/install.md";

        store.store_page(url, "# 安装\n正文内容。\n").unwrap();
        assert_eq!(
            store.read_page(url).unwrap().as_deref(),
            Some("# 安装\n正文内容。\n")
        );
        let bytes = fs::read(store.page_path(url)).unwrap();
        assert!(
            bytes.starts_with(&[0x1f, 0x8b]),
            "page must be gzip-compressed"
        );
    }

    #[test]
    fn legacy_raw_pages_are_discarded_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let shard = directory.path().join("pages/ab");
        fs::create_dir_all(&shard).unwrap();
        let raw = shard.join("abcdef.md");
        let current = shard.join("abcdef.md.gz");
        fs::write(&raw, "legacy").unwrap();
        fs::write(&current, "current").unwrap();

        remove_legacy_pages(&directory.path().join("pages")).unwrap();

        assert!(!raw.exists());
        assert!(current.exists());
    }

    #[test]
    fn cached_pages_not_present_in_the_catalog_are_pruned() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let retained_url = "https://example.com/retained.md";
        let removed_url = "https://example.com/removed.md";
        store.store_page(retained_url, "retained").unwrap();
        store.store_page(removed_url, "removed").unwrap();

        prune_cached_pages(&directory.path().join("pages"), &[retained_url.to_owned()]).unwrap();

        assert!(store.page_path(retained_url).exists());
        assert!(!store.page_path(removed_url).exists());
    }

    #[test]
    fn stored_sections_and_code_are_searchable_separately() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index(
                "https://example.com/install.md",
                "# 安装\n正文包含设备发现。\n\n```ts\nstartDiscovery();\n```\n",
            )
            .unwrap();

        let prose = store.search(&tree(), "设备发现", 10, None).unwrap();
        assert_eq!(prose[0].kind, "prose");
        let code = store.search(&tree(), "startDiscovery", 10, None).unwrap();
        assert_eq!(code[0].kind, "code");
        assert_eq!(code[0].language, "ts");
        let language = store.search(&tree(), "ts", 10, None).unwrap();
        assert_eq!(language[0].kind, "code");
        let uppercase_language = store.search(&tree(), "TS", 10, None).unwrap();
        assert_eq!(uppercase_language[0].kind, "code");
    }

    #[test]
    fn bigram_candidates_are_verified_against_the_original_text() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index(
                "https://example.com/install.md",
                "# 安装\nab 出现在前面，bc 出现在后面。\n",
            )
            .unwrap();

        assert!(store.search(&tree(), "abc", 10, None).unwrap().is_empty());
    }

    #[test]
    fn search_expands_past_a_window_filled_with_false_bigram_candidates() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        for index in 0..12 {
            store
                .store_and_index(
                    &format!("https://example.com/false-{index}.md"),
                    &format!("# 候选\n{}\n", "ab 分隔 bc。".repeat(20)),
                )
                .unwrap();
        }
        let expected = "https://example.com/true.md";
        store.store_and_index(expected, "# 命中\nabc\n").unwrap();

        let hits = store.search(&tree(), "abc", 1, None).unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, expected);
    }

    #[test]
    fn content_sync_skips_unchanged_pages_and_removes_deleted_pages() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let url = "https://example.com/install.md";
        store.store_page(url, "# 安装\n旧内容。\n").unwrap();
        let mut events = Vec::new();
        // Every phase below has the page cached, so a download would mean the
        // cache was not reused; failing here names the URL that was requested.
        let download = |requested: &str, _verbose: bool| {
            Err(anyhow::anyhow!("unexpected download of {requested}"))
        };

        let first = store
            .sync_content_with(
                &tree(),
                false,
                1,
                false,
                &mut |event| events.push(event),
                &download,
            )
            .unwrap();
        assert_eq!(
            (first.added, first.updated, first.removed),
            (1, 0, 0),
            "the first sync must index the cached page: {first:?}"
        );

        let unchanged = store
            .sync_content_with(
                &tree(),
                false,
                1,
                false,
                &mut |event| events.push(event),
                &download,
            )
            .unwrap();
        assert_eq!(
            (unchanged.added, unchanged.updated, unchanged.removed),
            (0, 0, 0),
            "a second sync over the same catalog must reuse the cached page: {unchanged:?}"
        );

        let empty = DocTree::from_json(r#"{"ub":"","c":[]}"#).unwrap();
        let removed = store
            .sync_content_with(
                &empty,
                false,
                1,
                false,
                &mut |event| events.push(event),
                &download,
            )
            .unwrap();
        assert_eq!(
            (removed.added, removed.updated, removed.removed),
            (0, 0, 1),
            "a catalog without the page must report exactly that removal: {removed:?}"
        );
        let hits = store.search(&empty, "新内容", 10, None).unwrap();
        assert!(
            hits.is_empty(),
            "the removed page must leave no searchable content, observed {hits:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                SyncProgress::Pages {
                    completed: 1,
                    total: 1
                }
            )),
            "the page phase must report its single page: {events:?}"
        );
    }

    /// Counter-example for the "unchanged" expectation above: it is not
    /// vacuous. A cached page that is gone (pruned, lost, or never stored) is
    /// downloaded again, and a body that differs from the manifest is reported
    /// as updated, with the new text searchable and the old text gone.
    #[test]
    fn content_sync_reindexes_a_page_whose_body_changed() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let url = "https://example.com/install.md";
        store.store_page(url, "# 安装\n旧内容。\n").unwrap();
        let cached_only = |requested: &str, _verbose: bool| {
            Err(anyhow::anyhow!("unexpected download of {requested}"))
        };

        // Establish the index and its manifest from the cached old body.
        let first = store
            .sync_content_with(&tree(), false, 1, false, &mut |_| {}, &cached_only)
            .unwrap();
        assert_eq!(
            (first.added, first.updated, first.removed),
            (1, 0, 0),
            "{first:?}"
        );

        // The cache is gone, so the page is downloaded again; the body above
        // the manifest differs, which must surface as an update rather than a
        // silent no-op.
        fs::remove_file(store.page_path(url)).unwrap();
        let download = |requested: &str, _verbose: bool| {
            assert_eq!(requested, url);
            Ok("# 安装\n新内容。\n".to_owned())
        };
        let summary = store
            .sync_content_with(&tree(), false, 1, false, &mut |_| {}, &download)
            .unwrap();

        assert_eq!(
            (
                summary.added,
                summary.updated,
                summary.removed,
                summary.downloaded,
                summary.reused
            ),
            (0, 1, 0, 1, 0),
            "{summary:?}"
        );
        assert_eq!(store.search(&tree(), "新内容", 10, None).unwrap().len(), 1);
        assert!(
            store
                .search(&tree(), "旧内容", 10, None)
                .unwrap()
                .is_empty(),
            "the replaced body must not stay searchable"
        );
    }

    /// Root and collection bodies used by the catalog-stage tests: one official
    /// Chinese collection carrying the same page id in two locales, the shape
    /// that blocked every sync before the catalog stage.
    const SYNC_ROOT: &str = "https://developer.huawei.com/config/llms.txt";
    const SYNC_COLLECTION: &str =
        "https://developer.huawei.com/consumer/cn/llms/docs-release-notes.txt";
    const SYNC_ROOT_BODY: &str = "- [Versions](https://developer.huawei.com/consumer/cn/llms/docs-release-notes.txt): 版本说明\n";
    const SYNC_MIXED_COLLECTION_BODY: &str = concat!(
        "- [版本说明-26.0.0](https://developer.huawei.com/consumer/en/doc/doccenter-release-notes/2600.md):en\n",
        "- [版本说明-26.0.0](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md):cn\n",
    );

    fn sync_request(force: bool) -> SyncRequest {
        SyncRequest {
            verbose: false,
            concurrency: 1,
            force,
        }
    }

    fn fetch_test_catalog(url: &str, _verbose: bool) -> Result<String> {
        match url {
            SYNC_ROOT => Ok(SYNC_ROOT_BODY.to_owned()),
            SYNC_COLLECTION => Ok(SYNC_MIXED_COLLECTION_BODY.to_owned()),
            other => Err(anyhow::anyhow!("no recorded body for {other}")),
        }
    }

    #[test]
    fn the_installed_catalog_keeps_only_the_collection_locale() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = directory.path().join("docs/catalog.json");

        let (categories, tree) = update_catalog_with(&catalog, false, &fetch_test_catalog).unwrap();

        assert_eq!(categories, 1);
        assert!(DocTree::load_cached(&catalog).unwrap().is_some());
        assert_eq!(
            tree.pages()
                .into_iter()
                .map(|page| page.url)
                .collect::<Vec<_>>(),
            ["https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md"]
        );
        assert!(!fs::read_to_string(&catalog).unwrap().contains("/en/"));
    }

    #[test]
    fn concurrent_first_lookups_sync_once_and_later_lookups_reuse_the_cache() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };

        let directory = tempfile::tempdir().unwrap();
        let catalog = directory.path().join("docs/catalog.json");
        let start = Barrier::new(2);
        let syncs = AtomicUsize::new(0);
        let fetches = AtomicUsize::new(0);
        let fetch = |url: &str, verbose: bool| {
            fetches.fetch_add(1, Ordering::Relaxed);
            fetch_test_catalog(url, verbose)
        };
        let lookup = || {
            start.wait();
            load_or_sync_catalog_with(&catalog, false, &fetch, || {
                syncs.fetch_add(1, Ordering::Relaxed);
            })
            .unwrap()
        };
        let [first, second] = thread::scope(|scope| {
            let a = scope.spawn(&lookup);
            let b = scope.spawn(&lookup);
            [a.join().unwrap(), b.join().unwrap()]
        });

        assert_eq!(syncs.into_inner(), 1);
        assert_eq!(fetches.into_inner(), 2);
        assert_eq!(first.pages()[0].url, second.pages()[0].url);
        let cached = load_or_sync_catalog_with(
            &catalog,
            false,
            &|_, _| panic!("a cached lookup must avoid the network"),
            || panic!("a cached lookup must not start a sync"),
        )
        .unwrap();
        assert_eq!(cached.pages()[0].url, first.pages()[0].url);
    }

    #[test]
    fn a_failed_first_lookup_leaves_no_catalog_and_can_be_retried() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = directory.path().join("docs/catalog.json");
        let error = load_or_sync_catalog_with(
            &catalog,
            false,
            &|_, _| anyhow::bail!("index host unreachable"),
            || {},
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("index host unreachable"));
        assert!(!catalog.exists());
        assert!(!catalog.with_extension("json.tmp").exists());

        let tree = load_or_sync_catalog_with(&catalog, false, &fetch_test_catalog, || {}).unwrap();
        assert_eq!(tree.categories.len(), 1);
        assert!(catalog.is_file());
    }

    #[test]
    fn a_failed_catalog_refresh_downloads_no_bodies_and_keeps_the_old_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().join("docs"));
        let catalog = directory.path().join("docs/catalog.json");
        fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        let installed = "previous catalog bytes\n";
        fs::write(&catalog, installed).unwrap();
        // A staging file left behind by an interrupted run must not be trusted.
        let staging = catalog.with_extension("json.tmp");
        fs::write(&staging, "stale staging\n").unwrap();
        let downloads = std::sync::Mutex::new(Vec::new());
        let download = |url: &str, _verbose: bool| {
            downloads.lock().unwrap().push(url.to_owned());
            Ok(String::new())
        };
        let fetch_index =
            |_url: &str, _verbose: bool| Err(anyhow::anyhow!("index host unreachable"));

        // `force` must not let a failed catalog build reach the body stage.
        let error = sync_content_with_sources(
            &store,
            &catalog,
            sync_request(true),
            &mut |_| {},
            &fetch_index,
            &download,
        )
        .unwrap_err();

        assert!(
            format!("{error:#}").contains("index host unreachable"),
            "{error:#}"
        );
        assert!(
            downloads.lock().unwrap().is_empty(),
            "a failed catalog build must not download a single body"
        );
        assert_eq!(fs::read_to_string(&catalog).unwrap(), installed);
        assert!(!staging.exists(), "this run's staging file must be removed");
    }

    #[test]
    fn a_failed_catalog_install_removes_the_staging_file() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().join("docs"));
        let catalog = directory.path().join("docs/catalog.json");
        // The installed name is occupied by a directory, so the install step
        // fails after the staging catalog has already been written.
        fs::create_dir_all(&catalog).unwrap();
        let fetch_index = |url: &str, _verbose: bool| match url {
            SYNC_ROOT => Ok(SYNC_ROOT_BODY.to_owned()),
            SYNC_COLLECTION => Ok(SYNC_MIXED_COLLECTION_BODY.to_owned()),
            other => Err(anyhow::anyhow!("no recorded body for {other}")),
        };
        let downloads = std::sync::Mutex::new(Vec::new());
        let download = |url: &str, _verbose: bool| {
            downloads.lock().unwrap().push(url.to_owned());
            Ok(String::new())
        };

        let error = sync_content_with_sources(
            &store,
            &catalog,
            sync_request(false),
            &mut |_| {},
            &fetch_index,
            &download,
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("failed to install catalog"),
            "{error:#}"
        );
        assert!(
            !catalog.with_extension("json.tmp").exists(),
            "the staging file must not survive a failed install"
        );
        assert!(
            downloads.lock().unwrap().is_empty(),
            "a failed catalog install must not download a single body"
        );
    }

    #[test]
    fn forced_content_sync_redownloads_pages_and_rebuilds_the_index() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let tree = tree();
        let url = "https://example.com/install.md";
        store
            .store_and_index(url, "# 安装\n旧正文标记。\n")
            .unwrap();
        let calls = std::sync::Mutex::new(Vec::new());
        let download = |requested: &str, verbose: bool| {
            calls.lock().unwrap().push(requested.to_owned());
            assert!(!verbose);
            Ok("# 安装\n新正文标记。\n".to_owned())
        };

        let summary = store
            .sync_content_with(&tree, false, 1, true, &mut |_| {}, &download)
            .unwrap();

        assert_eq!(calls.into_inner().unwrap(), [url]);
        assert_eq!((summary.downloaded, summary.reused), (1, 0));
        assert_eq!((summary.added, summary.updated, summary.removed), (1, 0, 0));
        assert_eq!(
            store.read_page(url).unwrap().as_deref(),
            Some("# 安装\n新正文标记。\n")
        );
        assert_eq!(store.search(&tree, "新正文", 10, None).unwrap().len(), 1);
        assert!(store.search(&tree, "旧正文", 10, None).unwrap().is_empty());
    }

    #[test]
    fn content_hash_changes_are_collected_for_incremental_indexing() {
        let url = "https://example.com/install.md";
        let mut previous = BTreeMap::new();
        previous.insert(url.to_owned(), content_hash("old"));
        let mut manifest = BTreeMap::new();
        let mut changed = Vec::new();
        let mut builder = None;

        collect_page(
            url,
            "new".to_owned(),
            Some(&previous),
            &mut manifest,
            &mut changed,
            &mut builder,
        )
        .unwrap();

        assert_eq!(changed, [(url.to_owned(), "new".to_owned())]);
        assert_eq!(manifest.get(url), Some(&content_hash("new")));
    }

    #[test]
    fn incremental_writes_compact_segments_once_they_accumulate() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());

        // Uncompacted, every one of these commits would leave a new single-page
        // segment behind; compaction must keep the count bounded instead.
        let writes = MAX_SEGMENTS_BEFORE_COMPACTION + 3;
        for i in 0..writes {
            store
                .store_and_index(
                    &format!("https://example.com/page{i}.md"),
                    &format!("# 页面\nmarker-a{i:02} 设备发现正文。\n"),
                )
                .unwrap();
        }
        let (index, _) = store.open_or_create_index().unwrap();
        let segment_count = index.searchable_segment_ids().unwrap().len();
        assert!(
            segment_count <= MAX_SEGMENTS_BEFORE_COMPACTION + 1,
            "compaction should bound the segment count, got {segment_count}"
        );

        // A marker from an early page survives the merges.
        let hits = store.search(&tree(), "a00", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.com/page0.md");

        // Re-indexing the same URL drops the old marker and keeps the new one,
        // even when compaction runs before the replacement commit.
        store
            .store_and_index(
                "https://example.com/page1.md",
                "# 页面\nmarker-b01 设备发现正文。\n",
            )
            .unwrap();
        let hits = store.search(&tree(), "a01", 10, None).unwrap();
        assert!(hits.is_empty(), "re-indexed page must drop its old marker");
        let hits = store.search(&tree(), "b01", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.com/page1.md");
    }

    #[test]
    fn prose_snippets_rewrite_catalog_links_before_truncation() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index(
                "https://example.com/install.md",
                "# 安装\n安装步骤相关[安装步骤](https://example.com/install.md)更多内容。\n",
            )
            .unwrap();
        let hits = store.search(&tree(), "安装步骤", 10, None).unwrap();
        assert_eq!(hits[0].kind, "prose");
        assert!(
            hits[0].snippet.contains("[安装步骤](hapx://install)"),
            "{}",
            hits[0].snippet
        );
        assert!(
            !hits[0].snippet.contains("https://example.com"),
            "{}",
            hits[0].snippet
        );
    }

    #[test]
    fn missing_index_is_rebuilt_from_downloaded_pages() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_page(
                "https://example.com/install.md",
                "# 安装\n这段正文介绍增量索引。\n",
            )
            .unwrap();
        let hits = store.search(&tree(), "增量索引", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn creating_the_current_index_discards_a_stale_generation() {
        let directory = tempfile::tempdir().unwrap();
        // An `index` directory with a mismatched version marker is stale.
        let stale = directory.path().join("index");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("meta.json"), b"stale").unwrap();
        fs::write(stale.join(VERSION_FILE), format!("{}\n", INDEX_VERSION + 1)).unwrap();

        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index("https://example.com/install.md", "# 安装\n正文。\n")
            .unwrap();

        assert!(store.index_path().is_dir());
        let stored: u32 = fs::read_to_string(store.index_path().join(VERSION_FILE))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(stored, INDEX_VERSION);
    }

    #[test]
    fn search_rebuilds_a_stale_version_index_from_pages() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_page(
                "https://example.com/install.md",
                "# 安装\n这段正文介绍设备发现。\n",
            )
            .unwrap();
        // An index carrying a future version marker must be discarded.
        let index = store.index_path();
        fs::create_dir_all(&index).unwrap();
        fs::write(index.join(VERSION_FILE), format!("{}\n", INDEX_VERSION + 1)).unwrap();

        let hits = store.search(&tree(), "设备发现", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "prose");
        let stored: u32 = fs::read_to_string(index.join(VERSION_FILE))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(stored, INDEX_VERSION);
    }

    #[test]
    fn a_matching_version_index_is_reused_without_rebuilding() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index("https://example.com/a.md", "# 页面\n标记一。\n")
            .unwrap();
        // A second page exists only in the cache; a matching-version index must
        // not rebuild (which would pick it up), so it stays invisible to search.
        store
            .store_page("https://example.com/b.md", "# 页面\n标记二。\n")
            .unwrap();

        let hits = store.search(&tree(), "标记二", 10, None).unwrap();
        assert!(
            hits.is_empty(),
            "matching-version index must be reused, not rebuilt"
        );
    }

    #[test]
    fn code_snippets_are_located_by_block_ordinal_within_a_section() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index(
                "https://example.com/api.md",
                "# API\n段前说明。\n\n```ts\nfirst();\n```\n\n中间说明。\n\n```ts\nsecond();\n```\n",
            )
            .unwrap();
        let hits = store.search(&tree(), "second", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "code");
        assert!(hits[0].snippet.contains("second();"), "{}", hits[0].snippet);
        assert!(!hits[0].snippet.contains("first();"), "{}", hits[0].snippet);
    }

    #[test]
    fn search_drops_hits_whose_cached_page_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let store = DocumentStore::new(directory.path().to_path_buf());
        let url = "https://example.com/install.md";
        store
            .store_and_index(url, "# 安装\n正文包含设备发现。\n")
            .unwrap();
        fs::remove_file(store.page_path(url)).unwrap();

        let hits = store.search(&tree(), "设备发现", 10, None).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn long_prose_is_split_at_a_bounded_size() {
        let prose = format!("短段落\n\n{}", "长".repeat(MAX_PROSE_CHARS + 1));
        let chunks = prose_chunks(&prose);

        assert_eq!(chunks.len(), 3);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.chars().count() <= MAX_PROSE_CHARS)
        );
    }

    #[test]
    fn snippet_starts_near_an_individual_case_insensitive_term() {
        let body = format!("{} TARGET 后续内容", "前".repeat(100));
        let result = snippet(&body, "missing target");

        assert!(result.starts_with('…'));
        assert!(result.contains("TARGET 后续内容"));
        assert!(!result.contains(&"前".repeat(60)));
    }
}
