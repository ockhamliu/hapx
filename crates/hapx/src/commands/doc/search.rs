use std::collections::HashSet;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::{context::Context, doc, output};

use super::{DocSearchArgs, DocSearchType};

#[derive(Debug, Serialize)]
struct SearchRecord {
    path: String,
    title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    section: String,
    scope: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    language: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    snippet: String,
    /// Page breadcrumb (category and intermediate directories), retained in
    /// JSON to disambiguate table rows whose snippet merely repeats the
    /// heading.
    #[serde(skip_serializing_if = "String::is_empty")]
    breadcrumb: String,
    #[serde(skip)]
    score: f32,
}

const DOC_SEARCH_FIELDS: &[output::Field] = &[
    output::field("path", "string", "Fetchable path"),
    output::field("title", "string", "Page title"),
    output::field("section", "string", "Section heading when present"),
    output::field("scope", "string", "catalog, content, or code"),
    output::field("language", "string", "Language when the scope is code"),
    output::field("snippet", "string", "Matching excerpt"),
    output::field("breadcrumb", "string", "Page breadcrumb"),
];

fn search_record(hit: &doc::SearchHit) -> SearchRecord {
    SearchRecord {
        path: hit.path.clone(),
        title: hit.title.clone(),
        section: String::new(),
        scope: "catalog",
        language: String::new(),
        snippet: hit.desc.clone(),
        breadcrumb: hit.breadcrumb.clone(),
        score: hit.score as f32 / 100.0,
    }
}

pub(super) fn search(
    tree: &doc::DocTree,
    args: DocSearchArgs,
    context: &Context,
) -> Result<String> {
    let store = crate::doc_index::DocumentStore::discover()?;
    if args.limit > 0
        && args.search_type != Some(DocSearchType::Catalog)
        && !args.query.join(" ").trim().is_empty()
    {
        store.prepare_index(tree, || {
            output::Progress::spinner(
                context,
                output::ProgressStatus::Indexing,
                "recovering documentation index",
            )
        })?;
    }
    search_with_store(tree, args, &store)
}

fn search_with_store(
    tree: &doc::DocTree,
    args: DocSearchArgs,
    store: &crate::doc_index::DocumentStore,
) -> Result<String> {
    let structured = output::JsonOutput::new(
        DOC_SEARCH_FIELDS,
        args.json.json,
        args.json.jq,
        "doc search",
    )?;
    let query = args.query.join(" ");
    if query.trim().is_empty() {
        bail!("documentation search query must not be empty");
    }
    // Structured output only needs the capped prefix, so it keeps the original
    // bounded catalog search (and its cost). The human-read notice needs the
    // total, which the old call hid by passing `args.limit` into the search
    // itself. Both print the same capped prefix, so `--json` stays byte-for-
    // byte identical.
    let catalog = if matches!(
        args.search_type,
        Some(DocSearchType::Content | DocSearchType::Code)
    ) {
        Vec::new()
    } else if structured.is_some() {
        tree.search(&query, args.limit)
    } else {
        tree.search(&query, usize::MAX)
    };
    let displayed = &catalog[..args.limit.min(catalog.len())];
    let pages = tree.pages();
    let content = if args.search_type == Some(DocSearchType::Catalog) {
        Vec::new()
    } else {
        let kind = match args.search_type {
            Some(DocSearchType::Content) => Some("prose"),
            Some(DocSearchType::Code) => Some("code"),
            _ => None,
        };
        store.search(tree, &query, args.limit.saturating_mul(2), kind)?
    };
    let mut records = collect_records(displayed, &content, &pages);
    // Hidden results are the candidates the query built and deduplicated but
    // the print cap withheld. The full-text window is bounded at `limit * 2`
    // (its existing cost budget); when it is full it may have withheld matches
    // it never counted, so the figure is only a floor.
    let (matched, lower_bound) = if structured.is_some() {
        (records.len(), false)
    } else {
        let matched = if displayed.len() == catalog.len() {
            records.len()
        } else {
            collect_records(&catalog, &content, &pages).len()
        };
        let saturated = args.limit > 0 && content.len() == args.limit.saturating_mul(2);
        (matched, saturated)
    };
    records.truncate(args.limit);
    // Snippets are raw body/description excerpts; shorten catalog links inside
    // them to `hapx://<id>` like every other printed markdown.
    let pages = doc::page_urls(tree);
    for record in &mut records {
        record.snippet = doc::rewrite_doc_links(&record.snippet, &pages);
    }
    // Only a query with no matches at all is "no documents match"; a zero cap
    // still hides the matches the notice names.
    if structured.is_none() && records.is_empty() && matched == 0 {
        return Ok(format!("No documents match `{query}`.\n"));
    }
    Ok(match structured {
        Some(output) => output.format(&serde_json::to_value(&records)?)?,
        None => {
            let shown = records.len();
            let mut out = String::new();
            for record in records {
                let marker = match record.scope {
                    "code" if !record.language.is_empty() => format!("code:{}", record.language),
                    other => other.to_owned(),
                };
                let heading = if record.section.is_empty() {
                    record.title.as_str()
                } else {
                    record.section.as_str()
                };
                out.push_str(&format!("{}  [{marker}]  {heading}\n", record.path));
                // The catalog often repeats a page title as its description;
                // drop a snippet that merely echoes the heading and show the
                // breadcrumb instead, so same-named pages stay distinguishable.
                if !record.snippet.is_empty() && record.snippet.trim() != heading.trim() {
                    out.push_str(&format!("  {}\n", record.snippet));
                } else if !record.breadcrumb.is_empty()
                    && record.breadcrumb.trim() != heading.trim()
                {
                    out.push_str(&format!("  {}\n", record.breadcrumb));
                }
            }
            if let Some(notice) = output::limit_notice(shown, matched, "result", lower_bound) {
                out.push_str(&notice);
            }
            out
        }
    })
}

/// Rank and deduplicate catalog and full-text hits into the record list,
/// leaving the display cap to the caller.
fn collect_records(
    catalog: &[doc::SearchHit],
    content: &[crate::doc_index::ContentHit],
    pages: &[doc::DocPage],
) -> Vec<SearchRecord> {
    let mut records = catalog
        .iter()
        .enumerate()
        .map(|(rank, hit)| {
            let mut record = search_record(hit);
            record.score = reciprocal_rank(rank);
            record
        })
        .collect::<Vec<_>>();
    records.extend(content.iter().enumerate().filter_map(|(rank, hit)| {
        let page = pages.iter().find(|page| page.url == hit.url)?;
        // Content paths root at the page id so `fetch <path>` works directly.
        let path = match doc::page_id(&hit.url) {
            Some(id) => format!("{id}{}", hit.outline_path),
            None => format!("{}{}", page.path, hit.outline_path),
        };
        Some(SearchRecord {
            path,
            title: page.title.clone(),
            section: hit.heading_path.clone(),
            scope: if hit.kind == "code" {
                "code"
            } else {
                "content"
            },
            language: hit.language.clone(),
            snippet: hit.snippet.clone(),
            breadcrumb: page.breadcrumb.clone(),
            score: reciprocal_rank(rank),
        })
    }));
    let content_paths = records
        .iter()
        .filter(|record| record.scope != "catalog")
        .map(|record| record.path.clone())
        .collect::<HashSet<_>>();
    records.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.path.cmp(&right.path))
    });
    // A catalog hit for a page the full-text index already covers is
    // redundant, and identical (path, scope, language) hits collapse; both
    // dedups run on the score-sorted list so the strongest hit survives.
    let mut seen = HashSet::new();
    records.retain(|record| {
        (record.scope != "catalog" || !content_paths.contains(&record.path))
            && seen.insert((record.path.clone(), record.scope, record.language.clone()))
    });
    records
}

fn reciprocal_rank(rank: usize) -> f32 {
    1.0 / (60 + rank + 1) as f32
}

#[cfg(test)]
mod tests {
    use super::super::testing::{ALIAS_BODY, ALIAS_URL, alias_tree, tree};
    use super::*;
    use crate::cli::JsonArgs;

    #[test]
    fn type_filter_runs_before_the_result_limit() {
        let tree = tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index(
                "https://example.com/install.md",
                "# 安装\n\n## 步骤\n安装正文。\n\n```ts\n安装();\n```\n",
            )
            .unwrap();
        for (search_type, scope) in [
            (DocSearchType::Catalog, "catalog"),
            (DocSearchType::Content, "content"),
            (DocSearchType::Code, "code"),
        ] {
            let output = search_with_store(
                &tree,
                DocSearchArgs {
                    search_type: Some(search_type),
                    query: vec!["安装".to_owned()],
                    limit: 1,
                    json: JsonArgs {
                        json: true,
                        jq: None,
                    },
                },
                &store,
            )
            .unwrap();
            let records: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(records.as_array().unwrap().len(), 1);
            assert_eq!(records[0]["scope"], scope);
        }
    }

    #[test]
    fn search_rewrites_the_official_browser_alias_in_snippets() {
        let tree = alias_tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        store.store_page(ALIAS_URL, ALIAS_BODY).unwrap();

        let output = search_with_store(
            &tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["接口变化".to_owned()],
                limit: 10,
                json: JsonArgs::default(),
            },
            &store,
        )
        .unwrap();

        assert!(output.contains("hapx://apidiff-7003"), "{output}");
        assert!(!output.contains("harmonyos-releases"), "{output}");
    }

    #[test]
    fn search_renders_table_and_json_results() {
        let tree = tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        let table = search_with_store(
            &tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["安装".to_owned()],
                limit: 10,
                json: JsonArgs::default(),
            },
            &store,
        )
        .unwrap();
        assert!(table.contains("install  [catalog]  安装"));
        assert!(table.contains("安装说明"));
        assert_eq!(table.lines().count(), 2);

        let json = search_with_store(
            &tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["安装".to_owned(), "说明".to_owned()],
                limit: 1,
                json: JsonArgs {
                    json: true,
                    jq: None,
                },
            },
            &store,
        )
        .unwrap();
        let records: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(records[0]["path"], "install");
        assert_eq!(records[0]["scope"], "catalog");
        assert_eq!(records[0]["snippet"], "安装说明");
        assert_eq!(records[0]["breadcrumb"], "Test");
        assert!(records[0].get("section").is_none());
        assert!(records[0].get("score").is_none());
    }

    #[test]
    fn search_replaces_redundant_descriptions_with_breadcrumbs() {
        let tree = tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        let output = search_with_store(
            &tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["沉浸光感".to_owned()],
                limit: 10,
                json: JsonArgs::default(),
            },
            &store,
        )
        .unwrap();
        // The catalog repeats a page title as its description; the breadcrumb
        // replaces the duplicate description line instead.
        assert_eq!(output, "immersive  [catalog]  沉浸光感\n  Test > 图形\n");

        // JSON keeps every field: the original description survives the table
        // deduplication and the breadcrumb disambiguates the result path.
        let json = search_with_store(
            &tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["沉浸光感".to_owned()],
                limit: 10,
                json: JsonArgs {
                    json: true,
                    jq: None,
                },
            },
            &store,
        )
        .unwrap();
        let records: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(records[0]["path"], "immersive");
        assert_eq!(records[0]["title"], "沉浸光感");
        assert_eq!(records[0]["snippet"], "沉浸光感");
        assert_eq!(records[0]["breadcrumb"], "Test > 图形");
    }

    #[test]
    fn search_reports_no_matches_in_table_output() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        let output = search_with_store(
            &tree(),
            DocSearchArgs {
                search_type: None,
                query: vec!["不存在".to_owned()],
                limit: 10,
                json: JsonArgs::default(),
            },
            &store,
        )
        .unwrap();
        assert!(output.contains("No documents match"));
    }

    #[test]
    fn search_snippets_shorten_catalog_links_to_hapx_ids() {
        let tree = tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        store
            .store_and_index(
                "https://example.com/install.md",
                "# 安装\n安装步骤相关[安装步骤](https://example.com/install.md)更多内容。\n",
            )
            .unwrap();
        let output = search_with_store(
            &tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["安装步骤".to_owned()],
                limit: 10,
                json: JsonArgs::default(),
            },
            &store,
        )
        .unwrap();
        assert!(output.contains("[安装步骤](hapx://install)"), "{output}");
        assert!(
            !output.contains("https://example.com/install.md"),
            "{output}"
        );
    }

    /// Three catalog pages match `安装`, so a cap of one or two must report
    /// what it withheld instead of silently dropping rows.
    fn multiple_matches() -> doc::DocTree {
        serde_json::from_str(
            r#"{
                "ub": "",
                "c": [{
                    "s": "docs-test",
                    "t": "Test",
                    "r": {
                        "n": "Test",
                        "k": [
                            {"n": "安装", "u": "https://example.com/install.md", "d": "安装说明"},
                            {"n": "安装说明", "u": "https://example.com/install2.md", "d": "安装指南"},
                            {"n": "安装步骤", "u": "https://example.com/install3.md", "d": "安装步骤"}
                        ]
                    }
                }]
            }"#,
        )
        .unwrap()
    }

    fn search_matches(tree: &doc::DocTree, limit: usize, json: JsonArgs) -> String {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        search_with_store(
            tree,
            DocSearchArgs {
                search_type: None,
                query: vec!["安装".to_owned()],
                limit,
                json,
            },
            &store,
        )
        .unwrap()
    }

    #[test]
    fn search_reports_the_results_hidden_by_the_limit() {
        let tree = multiple_matches();

        // The catalog search is not capped by `--limit`, so the total is known
        // even when only catalog matches are displayed.
        assert_eq!(
            search_matches(&tree, 1, JsonArgs::default()),
            "install  [catalog]  安装\n  安装说明\n2 more results not shown (--limit)\n"
        );
        let two = search_matches(&tree, 2, JsonArgs::default());
        assert_eq!(two.matches("[catalog]").count(), 2, "{two}");
        assert!(
            two.ends_with("1 more result not shown (--limit)\n"),
            "{two}"
        );

        // A limit that covers every match, or exceeds it, is not a truncation.
        for limit in [3, 10] {
            let complete = search_matches(&tree, limit, JsonArgs::default());
            assert_eq!(complete.matches("[catalog]").count(), 3, "{complete}");
            assert!(!complete.contains("not shown"), "{complete}");
        }

        // A zero cap prints nothing but still hides every match: it must not
        // claim that no documents matched.
        assert_eq!(
            search_matches(&tree, 0, JsonArgs::default()),
            "3 results not shown (--limit)\n"
        );
    }

    #[test]
    fn search_json_bytes_ignore_the_hidden_count() {
        let json = search_matches(
            &multiple_matches(),
            1,
            JsonArgs {
                json: true,
                jq: None,
            },
        );
        // The exact pre-fix bytes: the notice belongs to the human-read
        // channel only, and `--limit` still caps the array length.
        assert_eq!(
            json,
            "[\n  {\n    \"breadcrumb\": \"Test\",\n    \"path\": \"install\",\n    \"scope\": \"catalog\",\n    \"snippet\": \"安装说明\",\n    \"title\": \"安装\"\n  }\n]\n"
        );
    }

    /// Catalog pages whose bodies match `量子` but whose titles do not, so only
    /// the full-text index contributes results.
    fn content_only_matches() -> doc::DocTree {
        serde_json::from_str(
            r#"{
                "ub": "",
                "c": [{
                    "s": "docs-test",
                    "t": "Test",
                    "r": {
                        "n": "Test",
                        "k": [
                            {"n": "Alpha", "u": "https://example.com/alpha.md", "d": "first"},
                            {"n": "Beta", "u": "https://example.com/beta.md", "d": "second"},
                            {"n": "Gamma", "u": "https://example.com/gamma.md", "d": "third"},
                            {"n": "Delta", "u": "https://example.com/delta.md", "d": "fourth"}
                        ]
                    }
                }]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn search_reports_a_lower_bound_when_the_content_window_is_full() {
        let tree = content_only_matches();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());
        for page in tree.pages() {
            store
                .store_and_index(&page.url, &format!("# {}\n量子计算正文。\n", page.title))
                .unwrap();
        }
        let content_only = |limit: usize| {
            search_with_store(
                &tree,
                DocSearchArgs {
                    search_type: None,
                    query: vec!["量子".to_owned()],
                    limit,
                    json: JsonArgs::default(),
                },
                &store,
            )
            .unwrap()
        };

        // How many content matches the index really holds, measured with a
        // window nothing can saturate.
        let total = content_only(100).matches("[content]").count();
        assert!(total > 2, "the fixture must exceed one limit-1 window");

        // A one-row cap over-fetches only two hits, so the hidden count can
        // only be a floor, never an exact claim.
        let bounded = content_only(1);
        assert_eq!(bounded.matches("[content]").count(), 1, "{bounded}");
        assert!(
            bounded.ends_with("at least 1 more result not shown (--limit)\n"),
            "{bounded}"
        );

        // A window larger than the match set counts everything, so the notice
        // returns to its exact wording.
        let limit = total / 2 + 1;
        let hidden = total - limit;
        let plural = if hidden == 1 { "" } else { "s" };
        let exact = content_only(limit);
        assert!(
            exact.ends_with(&format!(
                "{hidden} more result{plural} not shown (--limit)\n"
            )),
            "{exact}"
        );
        assert!(!exact.contains("at least"), "{exact}");
    }
}
