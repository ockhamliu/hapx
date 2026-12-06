use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::{doc, output};

use super::{DocFetchArgs, DocInfoArgs};

#[derive(Debug, Serialize)]
struct InfoRecord {
    path: String,
    name: String,
    /// `hapx://<id>` reference; empty only when the page has no id.
    #[serde(skip_serializing_if = "String::is_empty")]
    uri: String,
    url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    desc: String,
}

const DOC_INFO_FIELDS: &[output::Field] = &[
    output::field("path", "string", "Numeric address"),
    output::field("name", "string", "Page name"),
    output::field("uri", "string", "hapx:// page reference when present"),
    output::field("url", "string", "Page url"),
    output::field("desc", "string", "Page description when present"),
];

pub(super) fn info(
    tree: &doc::DocTree,
    args: DocInfoArgs,
    resolver: doc::BodyFetcher<'_>,
) -> Result<String> {
    let structured =
        output::JsonOutput::new(DOC_INFO_FIELDS, args.json.json, args.json.jq, "doc info")?;
    let doc_path = doc::parse_doc_path(&args.reference)?;
    let located = doc::resolve_node(tree, &doc_path, resolver)?;
    match located.kind {
        doc::DocKind::Dir => bail!(
            "documentation path {} is a directory; use `doc ls` to browse it",
            located.address
        ),
        doc::DocKind::Page | doc::DocKind::Outline => {
            let record = InfoRecord {
                path: located.address.clone(),
                name: located.name.clone(),
                uri: doc::doc_uri(&located.url),
                url: located.url.clone(),
                desc: located.desc.clone(),
            };
            Ok(match structured {
                Some(output) => output.format(&serde_json::to_value(&record)?)?,
                None => match located.kind {
                    doc::DocKind::Outline => {
                        format!(
                            "path:  {}\nname:  {}\nkind:  outline\n",
                            record.path, record.name
                        )
                    }
                    _ => {
                        format!(
                            "path:  {}\nname:  {}\nuri:   {}\nurl:   {}\ndesc:  {}\n",
                            record.path, record.name, record.uri, record.url, record.desc
                        )
                    }
                },
            })
        }
    }
}

pub(super) fn fetch(
    tree: &doc::DocTree,
    args: DocFetchArgs,
    resolver: doc::BodyFetcher<'_>,
) -> Result<String> {
    let pages = doc::page_urls(tree);
    let doc_path = doc::parse_doc_path(&args.reference)?;
    let located = doc::resolve_node(tree, &doc_path, resolver)?;
    match located.kind {
        doc::DocKind::Dir => bail!(
            "documentation path {} is a directory and has no page body; use `doc ls {}` to browse it",
            located.address,
            located.address
        ),
        doc::DocKind::Page => {
            let body = resolver(&located.url).context("failed to fetch page body")?;
            let mut out = doc::rewrite_doc_links(&body, &pages);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            Ok(out)
        }
        doc::DocKind::Outline => {
            let slice = located.slice.as_deref().unwrap_or_default();
            let mut out = doc::rewrite_doc_links(slice, &pages);
            if !out.ends_with('\n') {
                out.push('\n');
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{INSTALL_BODY, alias_resolver, alias_tree, resolver, tree};
    use super::*;
    use crate::cli::JsonArgs;

    #[test]
    fn fetch_rewrites_the_official_browser_alias_and_downloads_the_catalog_url() {
        let tree = alias_tree();
        // `alias_resolver` answers only the catalog's downloadable route, so a
        // rewrite that also changed the fetched URL would fail here.
        let mut resolver = alias_resolver();
        let output = fetch(
            &tree,
            DocFetchArgs {
                reference: "1.1".to_owned(),
                refresh: false,
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(
            output,
            "# API变更清单\n\n参见[API变更清单](hapx://apidiff-7003)接口变化。\n"
        );
        assert!(!output.contains("harmonyos-releases"), "{output}");
    }

    #[test]
    fn info_renders_page_fields_and_rejects_directories() {
        let tree = tree();
        let mut resolver = |_: &str| Ok(String::new());
        let output = info(
            &tree,
            DocInfoArgs {
                reference: "1.1".to_owned(),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert!(output.contains("path:  install"));
        assert!(output.contains("name:  安装"));
        assert!(output.contains("uri:   hapx://install"));
        assert!(output.contains("url:   https://example.com/install.md"));
        let error = info(
            &tree,
            DocInfoArgs {
                reference: "1".to_owned(),
                json: JsonArgs {
                    json: true,
                    jq: None,
                },
            },
            &mut resolver,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("is a directory") && error.contains("`doc ls`"));
    }

    #[test]
    fn fetch_prints_only_the_requested_section_or_the_full_body() {
        let tree = tree();
        let mut resolver = resolver();
        let output = fetch(
            &tree,
            DocFetchArgs {
                reference: "1.1#1".to_owned(),
                refresh: false,
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "## 前置条件\ncond text\n");
        let output = fetch(
            &tree,
            DocFetchArgs {
                reference: "1.1".to_owned(),
                refresh: false,
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, INSTALL_BODY);
    }

    #[test]
    fn info_renders_an_outline_section() {
        let tree = tree();
        let mut resolver = resolver();
        let output = info(
            &tree,
            DocInfoArgs {
                reference: "1.1#2".to_owned(),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(
            output,
            "path:  install#2\nname:  安装步骤\nkind:  outline\n"
        );
    }

    #[test]
    fn outline_descent_rejects_out_of_range_sections() {
        let tree = tree();
        let mut resolver = resolver();
        // `安装步骤` has no sub-headings, so a deeper index is out of range.
        let error = fetch(
            &tree,
            DocFetchArgs {
                reference: "1.1#2.1".to_owned(),
                refresh: false,
            },
            &mut resolver,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("install#2.1") && error.contains("out of range"));
    }
}
