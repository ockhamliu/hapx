// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `index`: build a single JSON documentation catalog from the Huawei
//! HarmonyOS `llms.txt` indexes.
//!
//! Protocol (three levels): a root index lists collection indexes, and each
//! collection index lists pages. This crate parses all three levels, selects
//! each collection's own language ([`language`]), and folds the pages into one
//! logical tree per collection.
//!
//! Compilation does not download a catalog. The CLI uses this crate to sync
//! the user's local catalog at runtime.

pub mod fetch;
pub mod language;
pub mod model;
pub mod parse;
pub mod snapshot;
pub mod tree;

use std::{collections::HashMap, fs, path::Path};

use anyhow::{Context as _, Result, bail};

use language::select_collection;
use model::{Category, DocTree, Node};
use parse::{parse_collection, parse_items};
use tree::build_tree;

/// Default root index URL.
pub const DEFAULT_ROOT: &str = "https://developer.huawei.com/config/llms.txt";

/// Download the llms.txt indexes and write the combined catalog as JSON.
///
/// Fetches the root index (`root` overrides it), then every collection index
/// it lists, selects each collection's own language, folds the pages into
/// per-collection trees, and writes the result to `out`, creating parent
/// directories as needed. Returns the number of categories written. The
/// catalog is validated ([`validate_catalog`]) before anything is written, so
/// a failed or degenerate refresh never replaces a usable artifact.
pub fn sync(out: &Path, root: Option<&str>, verbose: bool) -> Result<usize> {
    sync_with(out, root, verbose, &fetch::fetch_text)
}

/// [`sync`] with the text fetcher injected, so catalog builds can run
/// hermetically against recorded fixtures without reaching the network.
pub fn sync_with(
    out: &Path,
    root: Option<&str>,
    verbose: bool,
    fetch: fetch::TextFetcher<'_>,
) -> Result<usize> {
    let root_text = fetch(root.unwrap_or(DEFAULT_ROOT), verbose).context("fetch root index")?;
    let root_items = parse_items(&root_text).context("parse root index")?;

    let mut categories = Vec::new();
    let mut urls = Vec::new();
    for item in &root_items {
        let slug = slug_of_url(&item.url)
            .with_context(|| format!("cannot derive slug from {}", item.url))?;
        let collection_text =
            fetch(&item.url, verbose).with_context(|| format!("fetch {}", item.url))?;
        let collection = parse_collection(&collection_text)
            .with_context(|| format!("parse collection index {}", item.url))?;
        // Language selection runs before the tree, the shared base and the
        // uniqueness check: the catalog must never be built from a record set
        // that mixes locales.
        let selection = select_collection(&item.url, &collection.items)
            .with_context(|| format!("select records of collection {}", item.url))?;
        if verbose {
            match selection.locale.as_deref() {
                Some(locale) => eprintln!(
                    "{}: language {locale}: {} pages kept, {} records excluded",
                    item.url,
                    selection.kept(),
                    selection.excluded
                ),
                None => eprintln!(
                    "{}: no language selection (not an official collection): {} pages kept",
                    item.url,
                    selection.kept()
                ),
            }
        }
        let locale = selection.locale.as_deref().unwrap_or_default();
        if selection.locale.is_some() && selection.items.is_empty() {
            bail!(
                "collection {} lists no `{locale}` pages after language selection \
                 ({} records excluded); refusing to build an empty catalog",
                item.url,
                selection.excluded
            );
        }
        urls.extend(selection.items.iter().map(|item| item.url.clone()));
        categories.push(Category {
            slug,
            title: item.title.clone(),
            tree: build_tree(&selection.items, &item.title),
        });
    }

    let url_base = common_url_base(&urls);
    if !url_base.is_empty() {
        for category in &mut categories {
            strip_url_base(&mut category.tree, &url_base);
        }
    }

    let doc = DocTree {
        url_base,
        categories,
    };
    validate_catalog(&doc)?;
    let json = serde_json::to_string(&doc).context("serialize doc tree")?;
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::write(out, format!("{json}\n")).with_context(|| format!("write {}", out.display()))?;
    Ok(doc.categories.len())
}

/// The longest common directory prefix of `urls`, ending at a `/`; empty when
/// the URLs share no usable prefix.
fn common_url_base(urls: &[String]) -> String {
    let Some(first) = urls.first() else {
        return String::new();
    };
    let mut prefix_len = first.len();
    for url in &urls[1..] {
        let common = first
            .as_bytes()
            .iter()
            .zip(url.as_bytes())
            .take_while(|(a, b)| a == b)
            .count();
        prefix_len = prefix_len.min(common);
    }
    // Snap back to a UTF-8 boundary so slicing cannot panic on exotic IDs.
    while prefix_len > 0 && !first.is_char_boundary(prefix_len) {
        prefix_len -= 1;
    }
    let prefix = &first[..prefix_len];
    match prefix.rfind('/') {
        Some(cut) => prefix[..=cut].to_owned(),
        None => String::new(),
    }
}

/// Rewrite every page URL of `node` to be relative to `base`.
fn strip_url_base(node: &mut Node, base: &str) {
    match node {
        Node::Dir { children, .. } => {
            for child in children {
                strip_url_base(child, base);
            }
        }
        Node::Page { url, .. } => {
            if let Some(rest) = url.strip_prefix(base) {
                *url = rest.to_owned();
            }
        }
    }
}

/// The page id of a documentation URL: the last path segment with any query,
/// fragment, or `.md`/`.html` extension stripped, e.g. `.../arkts-x.md` and
/// `.../arkts-x` both yield `arkts-x`. `None` when the URL has no usable
/// segment (empty, or ending in `/`).
pub fn page_id(url: &str) -> Option<String> {
    let last = url
        .rsplit('/')
        .next()
        .expect("rsplit always yields a segment");
    if last.is_empty() {
        return None;
    }
    let mut stem = last
        .split(['?', '#'])
        .next()
        .expect("split always yields at least one segment");
    let lower = stem.to_ascii_lowercase();
    stem = if lower.ends_with(".md") {
        &stem[..stem.len() - 3]
    } else if lower.ends_with(".html") {
        &stem[..stem.len() - 5]
    } else if lower.ends_with(".htm") {
        &stem[..stem.len() - 4]
    } else {
        stem
    };
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_owned())
    }
}

/// Whether the literal URL text carries a `.` or `..` path segment.
///
/// [`url::Url`] resolves those segments away before a path can be inspected, so
/// every rule that authenticates an origin by path shape must reject them from
/// the raw text first: a URL must not become official merely by *resolving*
/// into an official path.
pub fn raw_path_has_traversal(url: &str) -> bool {
    url.split(['?', '#'])
        .next()
        .unwrap_or(url)
        .split('/')
        .any(|segment| segment == "." || segment == "..")
}

/// Validate that a catalog is a usable artifact.
///
/// A usable catalog describes at least one collection carrying at least one
/// page, and every page id is unique after case folding. An empty catalog
/// (for example one produced against an unreachable or degraded upstream)
/// would silently disable `doc` browsing, and an id collision would make
/// `hapx doc fetch <id>` ambiguous, so both are refused here — the single
/// source of truth shared by network sync and snapshot installation.
pub fn validate_catalog(doc: &DocTree) -> Result<()> {
    if doc.categories.is_empty() {
        bail!("catalog is empty: the root index listed no collections");
    }
    let pages: usize = doc
        .categories
        .iter()
        .map(|category| count_pages(&category.tree))
        .sum();
    if pages == 0 {
        bail!(
            "catalog is empty: {} collections carry no documentation pages",
            doc.categories.len()
        );
    }
    let mut seen: HashMap<String, (String, String)> = HashMap::new();
    collect_page_ids(&doc.categories, &mut seen)
}

/// Number of page leaves in a subtree.
pub(crate) fn count_pages(node: &Node) -> usize {
    match node {
        Node::Page { .. } => 1,
        Node::Dir { children, .. } => children.iter().map(count_pages).sum(),
    }
}

fn collect_page_ids(
    nodes: &[Category],
    seen: &mut HashMap<String, (String, String)>,
) -> Result<()> {
    for category in nodes {
        check_page_ids(&category.tree, &category.slug, seen)?;
    }
    Ok(())
}

fn check_page_ids(
    node: &Node,
    collection: &str,
    seen: &mut HashMap<String, (String, String)>,
) -> Result<()> {
    match node {
        Node::Dir { children, .. } => {
            for child in children {
                check_page_ids(child, collection, seen)?;
            }
            Ok(())
        }
        Node::Page { url, .. } => {
            let Some(id) = page_id(url) else {
                return Ok(());
            };
            let key = id.to_lowercase();
            if let Some((previous, previous_collection)) =
                seen.insert(key, (url.clone(), collection.to_owned()))
                && previous != *url
            {
                bail!(
                    "page id `{id}` is shared by {previous} and {url} (collections \
                     {previous_collection} and {collection}); page ids must be unique across \
                     the catalog"
                );
            }
            Ok(())
        }
    }
}

/// Derive a collection slug from its root-index URL, e.g. the filename
/// `docs-getting-started.txt` becomes `docs-getting-started`.
fn slug_of_url(url: &str) -> Result<String> {
    let file = url.rsplit('/').next().context("URL has no path")?;
    let slug = file.strip_suffix(".txt").unwrap_or(file);
    if slug.is_empty() {
        anyhow::bail!("empty slug from {url}");
    }
    Ok(slug.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_slugs_from_url_paths_and_plain_file_names() {
        assert_eq!(
            slug_of_url("https://example.test/llms/docs-getting-started.txt").unwrap(),
            "docs-getting-started"
        );
        assert_eq!(
            slug_of_url("capabilities.index").unwrap(),
            "capabilities.index"
        );
    }

    #[test]
    fn rejects_urls_without_a_file_name() {
        for url in ["", "https://example.test/"] {
            assert!(slug_of_url(url).is_err(), "unexpectedly accepted {url:?}");
        }
    }

    #[test]
    fn url_base_stops_at_a_directory_separator() {
        let urls = vec![
            "https://example.test/doc/a/page.md".to_owned(),
            "https://example.test/doc/b/page.md".to_owned(),
            "https://example.test/doc/c/page.md".to_owned(),
        ];
        assert_eq!(common_url_base(&urls), "https://example.test/doc/");
    }

    #[test]
    fn url_base_is_empty_without_shared_paths_or_urls() {
        assert_eq!(common_url_base(&[]), "");
        // Differs only beyond an authority: the shared `http://` (ending in a
        // separator) is still a valid, if barely useful, base.
        assert_eq!(
            common_url_base(&[
                "http://a.test/x.md".to_owned(),
                "http://b.test/y.md".to_owned()
            ]),
            "http://"
        );
        let one = vec!["https://a.test/only.md".to_owned()];
        assert_eq!(common_url_base(&one), "https://a.test/");
    }

    #[test]
    fn page_ids_strip_extensions_query_and_fragments() {
        assert_eq!(
            page_id("https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-x.md"),
            Some("arkts-x".to_owned())
        );
        assert_eq!(
            page_id("https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-x"),
            Some("arkts-x".to_owned())
        );
        assert_eq!(
            page_id("https://example.test/doc/overview.HTML"),
            Some("overview".to_owned())
        );
        assert_eq!(
            page_id("https://example.test/doc/guide.html#setup?q=1"),
            Some("guide".to_owned())
        );
        // No usable last segment: nothing to address.
        assert_eq!(page_id("https://example.test/"), None);
        assert_eq!(page_id(""), None);
    }

    #[test]
    fn rejects_catalogs_with_duplicate_page_ids() {
        let tree = DocTree {
            url_base: "https://example.test/".to_owned(),
            categories: vec![Category {
                slug: "docs-test".to_owned(),
                title: "Test".to_owned(),
                tree: Node::Dir {
                    name: "r".to_owned(),
                    children: vec![
                        Node::page("a", "guides/faq.md", ""),
                        Node::page("b", "other/faq.md", ""),
                    ],
                },
            }],
        };
        let error = validate_catalog(&tree).unwrap_err().to_string();
        assert!(
            error.contains("`faq`") && error.contains("must be unique"),
            "{error}"
        );

        // The same page repeated (identical URL) is not a collision.
        let tree = DocTree {
            url_base: String::new(),
            categories: vec![Category {
                slug: "docs-test".to_owned(),
                title: "Test".to_owned(),
                tree: Node::Dir {
                    name: "r".to_owned(),
                    children: vec![
                        Node::page("a", "https://example.test/faq.md", ""),
                        Node::page("a", "https://example.test/faq.md", ""),
                    ],
                },
            }],
        };
        assert!(validate_catalog(&tree).is_ok());
    }

    #[test]
    fn rejects_empty_catalogs() {
        // A root index that listed no collections.
        let error = validate_catalog(&DocTree {
            url_base: String::new(),
            categories: Vec::new(),
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("no collections"), "{error}");

        // Collections whose trees carry no pages at all.
        let error = validate_catalog(&DocTree {
            url_base: String::new(),
            categories: vec![Category {
                slug: "docs-empty".to_owned(),
                title: "Empty".to_owned(),
                tree: Node::Dir {
                    name: String::new(),
                    children: Vec::new(),
                },
            }],
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("no documentation pages"), "{error}");

        // One category with one page is usable.
        let tree = DocTree {
            url_base: String::new(),
            categories: vec![Category {
                slug: "docs-one".to_owned(),
                title: "One".to_owned(),
                tree: Node::page("a", "https://example.test/a.md", ""),
            }],
        };
        assert!(validate_catalog(&tree).is_ok());
    }

    #[test]
    fn strips_the_shared_base_from_pages_and_keeps_other_urls() {
        let base = "https://example.test/doc/";
        let mut node = Node::Dir {
            name: "root".to_owned(),
            children: vec![
                Node::Page {
                    name: "a".to_owned(),
                    url: "https://example.test/doc/a.md".to_owned(),
                    desc: String::new(),
                },
                Node::Page {
                    name: "b".to_owned(),
                    url: "https://elsewhere.test/b.md".to_owned(),
                    desc: String::new(),
                },
            ],
        };
        strip_url_base(&mut node, base);
        let Node::Dir { children, .. } = &node else {
            panic!("root must be a dir");
        };
        let [Node::Page { url: moved, .. }, Node::Page { url: kept, .. }] = children.as_slice()
        else {
            panic!("expected two page children");
        };
        assert_eq!(moved, "a.md");
        assert_eq!(kept, "https://elsewhere.test/b.md");
    }
}
