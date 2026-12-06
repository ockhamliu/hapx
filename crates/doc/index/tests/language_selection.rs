// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Collection language selection at the catalog build boundary.
//!
//! Upstream mixes locales inside one collection index; a build must select the
//! collection's own language *before* the tree, the shared URL base and the
//! page-id uniqueness check, or nothing can be synced at all. Every test here
//! is hermetic: a recording fetcher over fixed bodies, temporary output paths,
//! no network.

use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};

use index::{DEFAULT_ROOT, model::Node, snapshot::refresh_snapshot_with, sync_with};
use sha2::{Digest as _, Sha256};

const ROOT_URL: &str = DEFAULT_ROOT;
const CN_COLLECTION_URL: &str =
    "https://developer.huawei.com/consumer/cn/llms/docs-release-notes.txt";
const FR_COLLECTION_URL: &str =
    "https://developer.huawei.com/consumer/fr/llms/docs-release-notes.txt";
const CUSTOM_COLLECTION_URL: &str = "https://mirror.example/llms/docs-release-notes.txt";

/// The shared base the selected Chinese records have in common.
const CN_DOC_BASE: &str = "https://developer.huawei.com/consumer/cn/doc/";

const ROOT_BODY: &str = r#"update_time: 2026-10-15T20:03:48.812890542Z

### Versions

- [HarmonyOS Versions](https://developer.huawei.com/consumer/cn/llms/docs-release-notes.txt): 版本说明
"#;

/// The minimal upstream shape that used to block every sync: one collection
/// carrying the same page id under two locales. The two Chinese pages live in
/// different directories, so the selected records still share the `/doc/` base
/// rather than the release-notes directory.
const CN_EN_MIXED_COLLECTION: &str = r#"# HarmonyOS Versions
update_time: 2026-10-15T20:03:48.812890542Z

- [版本说明-26.0.0](https://developer.huawei.com/consumer/en/doc/doccenter-release-notes/2600.md):26.0.0
- [版本说明-26.0.0](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md):26.0.0
- [版本说明-API变更清单](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-2600.md):API变更清单
- [指南-基础入门](https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/getting-started.md):入门
"#;

/// The same records in a different document order: the *selection* may not
/// depend on the order upstream publishes them in.
const EN_CN_MIXED_COLLECTION: &str = r#"# HarmonyOS Versions

- [指南-基础入门](https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/getting-started.md):入门
- [版本说明-API变更清单](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-2600.md):API变更清单
- [版本说明-26.0.0](https://developer.huawei.com/consumer/en/doc/doccenter-release-notes/2600.md):26.0.0
- [版本说明-26.0.0](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md):26.0.0
"#;

/// A collection whose records are all English, so the Chinese selection is empty.
const EN_ONLY_COLLECTION: &str = r#"# HarmonyOS Versions

- [版本说明-26.0.0](https://developer.huawei.com/consumer/en/doc/doccenter-release-notes/2600.md):26.0.0
"#;

/// A genuine same-locale collision: one id under two different Chinese URLs.
const CN_COLLISION_COLLECTION: &str = r#"# HarmonyOS Versions

- [版本说明-26.0.0](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md):26.0.0
- [版本说明-2600 副本](https://developer.huawei.com/consumer/cn/doc/other-notes/2600.md):副本
"#;

/// A collection with a single Chinese record, used for custom-root runs.
const CN_ONLY_COLLECTION: &str = r#"# HarmonyOS Versions

- [版本说明-26.0.0](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/2600.md):26.0.0
"#;

fn custom_root(http_collection: &str) -> String {
    format!("- [HarmonyOS Versions]({http_collection}): 版本说明\n")
}

/// A fetcher over recorded bodies that records every URL it was asked for.
struct RecordingFetcher {
    bodies: BTreeMap<String, String>,
    requested: Mutex<Vec<String>>,
}

impl RecordingFetcher {
    fn new(entries: &[(&str, &str)]) -> Self {
        Self {
            bodies: entries
                .iter()
                .map(|(url, body)| ((*url).to_owned(), (*body).to_owned()))
                .collect(),
            requested: Mutex::new(Vec::new()),
        }
    }

    fn fetch(&self, url: &str, _verbose: bool) -> anyhow::Result<String> {
        self.requested.lock().unwrap().push(url.to_owned());
        self.bodies
            .get(url)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no recorded body for {url}"))
    }

    fn requested(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }
}

fn sync(fetcher: &RecordingFetcher, out: &Path) -> anyhow::Result<usize> {
    let fetch = |url: &str, verbose: bool| fetcher.fetch(url, verbose);
    sync_with(out, Some(ROOT_URL), false, &fetch)
}

/// Every `(title, url)` page leaf of a subtree.
fn collect_pages(node: &Node, pages: &mut Vec<(String, String)>) {
    match node {
        Node::Dir { children, .. } => {
            for child in children {
                collect_pages(child, pages);
            }
        }
        Node::Page { name, url, .. } => pages.push((name.clone(), url.clone())),
    }
}

fn catalog_pages(path: &Path) -> Vec<(String, String)> {
    let doc: index::model::DocTree =
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let mut pages = Vec::new();
    for category in &doc.categories {
        collect_pages(&category.tree, &mut pages);
    }
    pages
}

#[test]
fn a_collection_that_mixes_locales_builds_a_cn_only_catalog() {
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, ROOT_BODY),
        (CN_COLLECTION_URL, CN_EN_MIXED_COLLECTION),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("catalog.json");

    let categories = sync(&fetcher, &out).unwrap();

    assert_eq!(categories, 1);
    assert_eq!(fetcher.requested(), [ROOT_URL, CN_COLLECTION_URL]);

    let bytes = fs::read_to_string(&out).unwrap();
    assert!(!bytes.contains("consumer/en"), "{bytes}");
    let doc: index::model::DocTree = serde_json::from_str(&bytes).unwrap();
    assert_eq!(doc.url_base, CN_DOC_BASE);

    let pages = catalog_pages(&out);
    let mut ids: Vec<String> = pages
        .iter()
        .map(|(_, url)| index::page_id(url).unwrap())
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        ["2600", "apidiff-2600", "getting-started"],
        "{pages:?}"
    );
    assert!(
        pages
            .iter()
            .all(|(_, url)| url.starts_with("doccenter-release-notes/")
                || url.starts_with("harmonyos-guides/")),
        "{pages:?}"
    );
}

#[test]
fn selection_is_independent_of_the_upstream_record_order() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first.json");
    let second = directory.path().join("second.json");

    sync(
        &RecordingFetcher::new(&[
            (ROOT_URL, ROOT_BODY),
            (CN_COLLECTION_URL, CN_EN_MIXED_COLLECTION),
        ]),
        &first,
    )
    .unwrap();
    sync(
        &RecordingFetcher::new(&[
            (ROOT_URL, ROOT_BODY),
            (CN_COLLECTION_URL, EN_CN_MIXED_COLLECTION),
        ]),
        &second,
    )
    .unwrap();

    // The two collection bodies list the same records in a different order;
    // the selection keeps the same Chinese pages either way. (Document order
    // still shapes sibling order inside the tree, so the selected *sets* are
    // compared, not the artifact bytes.)
    let first_pages = catalog_pages(&first);
    let second_pages = catalog_pages(&second);
    let mut first_ids: Vec<String> = first_pages
        .iter()
        .map(|(_, url)| index::page_id(url).unwrap())
        .collect();
    let mut second_ids: Vec<String> = second_pages
        .iter()
        .map(|(_, url)| index::page_id(url).unwrap())
        .collect();
    first_ids.sort();
    second_ids.sort();
    assert_eq!(first_ids, second_ids);
    assert_eq!(first_ids, ["2600", "apidiff-2600", "getting-started"]);
    for path in [&first, &second] {
        let doc: index::model::DocTree =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(doc.url_base, CN_DOC_BASE, "{}", path.display());
        assert!(!fs::read_to_string(path).unwrap().contains("consumer/en"));
    }
}

#[test]
fn a_real_same_language_collision_is_refused_with_the_collection_and_both_urls() {
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, ROOT_BODY),
        (CN_COLLECTION_URL, CN_COLLISION_COLLECTION),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("catalog.json");

    let error = sync(&fetcher, &out).unwrap_err().to_string();

    assert!(error.contains("`2600`"), "{error}");
    assert!(error.contains("doccenter-release-notes/2600.md"), "{error}");
    assert!(error.contains("other-notes/2600.md"), "{error}");
    assert!(error.contains("docs-release-notes"), "{error}");
    assert!(error.contains("must be unique"), "{error}");
    assert!(!out.exists(), "a refused build must install nothing");
}

#[test]
fn an_empty_selection_is_refused_and_keeps_the_previous_catalog() {
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, ROOT_BODY),
        (CN_COLLECTION_URL, EN_ONLY_COLLECTION),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("catalog.json");
    fs::write(&out, "previous catalog bytes\n").unwrap();

    let error = sync(&fetcher, &out).unwrap_err().to_string();

    assert!(error.contains(CN_COLLECTION_URL), "{error}");
    assert!(error.contains("no `cn` pages"), "{error}");
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "previous catalog bytes\n",
        "a refused build must not replace the installed catalog"
    );
}

#[test]
fn a_fetch_failure_keeps_the_previous_catalog() {
    // The collection body is deliberately not recorded, so the fetcher fails.
    let fetcher = RecordingFetcher::new(&[(ROOT_URL, ROOT_BODY)]);
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("catalog.json");
    fs::write(&out, "previous catalog bytes\n").unwrap();

    let error = sync(&fetcher, &out).unwrap_err().to_string();

    assert!(error.contains(CN_COLLECTION_URL), "{error}");
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "previous catalog bytes\n"
    );
}

#[test]
fn an_unsupported_official_locale_is_refused() {
    let root = format!("- [HarmonyOS Versions]({FR_COLLECTION_URL}): 版本说明\n");
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, root.as_str()),
        (FR_COLLECTION_URL, CN_EN_MIXED_COLLECTION),
    ]);
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("catalog.json");
    fs::write(&out, "previous catalog bytes\n").unwrap();

    let error = sync(&fetcher, &out).unwrap_err();

    let error = format!("{error:#}");
    assert!(error.contains(FR_COLLECTION_URL), "{error}");
    assert!(error.contains("`fr`"), "{error}");
    assert!(error.contains("cn, en"), "{error}");
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "previous catalog bytes\n"
    );
}

#[test]
fn a_custom_root_keeps_every_record_and_never_silently_deduplicates() {
    let root = custom_root(CUSTOM_COLLECTION_URL);
    let directory = tempfile::tempdir().unwrap();

    // No filtering for a non-official source: the same id under two locales is
    // a real collision and must still fail loudly rather than be deduplicated.
    let out = directory.path().join("collision.json");
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, root.as_str()),
        (CUSTOM_COLLECTION_URL, CN_EN_MIXED_COLLECTION),
    ]);
    let error = sync(&fetcher, &out).unwrap_err().to_string();
    assert!(error.contains("must be unique"), "{error}");
    assert!(!out.exists());

    // A custom collection carrying one locale builds as before.
    let out = directory.path().join("custom.json");
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, root.as_str()),
        (CUSTOM_COLLECTION_URL, CN_ONLY_COLLECTION),
    ]);
    assert_eq!(sync(&fetcher, &out).unwrap(), 1);
    assert_eq!(catalog_pages(&out).len(), 1);
}

#[test]
fn a_refresh_installs_a_reproducible_catalog_and_provenance_pair() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    let fetcher = RecordingFetcher::new(&[
        (ROOT_URL, ROOT_BODY),
        (CN_COLLECTION_URL, CN_EN_MIXED_COLLECTION),
    ]);
    let fetch = |url: &str, verbose: bool| fetcher.fetch(url, verbose);

    let provenance =
        refresh_snapshot_with(&first, Some(ROOT_URL), false, 1_700_000_000, &fetch).unwrap();

    assert_eq!(provenance.categories, 1);
    assert_eq!(provenance.pages, 3, "provenance counts the selected pages");
    assert_eq!(provenance.source_root, ROOT_URL);
    let bytes = fs::read(first.join("catalog.json")).unwrap();
    assert_eq!(
        provenance.catalog_sha256,
        format!("{:x}", Sha256::digest(&bytes))
    );
    let mut entries: Vec<String> = fs::read_dir(&first)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, ["catalog.json", "provenance.json"]);

    // The same fixtures build the same catalog again: the snapshot is
    // reproducible, not order- or locale-dependent.
    refresh_snapshot_with(&second, Some(ROOT_URL), false, 1_700_000_000, &fetch).unwrap();
    assert_eq!(fs::read(second.join("catalog.json")).unwrap(), bytes);
}
