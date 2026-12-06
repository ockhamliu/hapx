use anyhow::Result;
use serde::Serialize;

use crate::{context::Context, doc, output};

use super::{DocListArgs, DocTreeArgs};

/// A node rendered for machine consumption. `kind` is "dir" or "page"; dirs
/// keep an empty `url` and `uri`. The trailing-slash distinction is applied
/// only to text output, so JSON keeps the plain `name`.
#[derive(Debug, Serialize)]
struct Record {
    index: String,
    name: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    url: String,
    /// `hapx://<id>` reference, present only for pages with an id.
    #[serde(skip_serializing_if = "String::is_empty")]
    uri: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    desc: String,
}

const DOC_LIST_FIELDS: &[output::Field] = &[
    output::field("index", "string", "Numeric address or outline id"),
    output::field("name", "string", "Node name"),
    output::field("kind", "string", "dir or page"),
    output::field("url", "string", "Page url when the node is a page"),
    output::field("uri", "string", "hapx:// page reference when present"),
    output::field("desc", "string", "Node description when present"),
];

impl Record {
    fn from_entry(entry: doc::TreeEntry) -> Record {
        Record {
            index: entry.address,
            name: entry.name,
            kind: entry.kind,
            uri: doc::doc_uri(&entry.url),
            url: entry.url,
            desc: entry.desc,
        }
    }

    fn from_child(child: &doc::DocChild) -> Record {
        Record {
            index: child.address.clone(),
            name: child.name.clone(),
            kind: if child.can_descend { "dir" } else { "page" },
            uri: doc::doc_uri(&child.url),
            url: child.url.clone(),
            desc: child.desc.clone(),
        }
    }
}

/// Render a record list: pretty JSON when structured output is requested,
/// otherwise one `plain_line` per record.
fn render_doc_records(
    records: &[Record],
    structured: Option<output::JsonOutput>,
) -> Result<String> {
    Ok(match structured {
        Some(output) => output.format(&serde_json::to_value(records)?)?,
        None => {
            let mut out = String::new();
            for record in records {
                out.push_str(&plain_line("", &record.index, &record.name, record.kind));
                out.push('\n');
            }
            out
        }
    })
}

/// Page-body fallback when a node has nothing to browse (a heading-less page,
/// or an outline section with no sub-headings): table mode prints the
/// body (catalog links shortened to `hapx://` ids), truncated to
/// [`MAX_FALLBACK_LINES`] lines with a pointer to `doc fetch` when lines were
/// cut; JSON keeps the empty list.
const MAX_FALLBACK_LINES: usize = 20;

fn page_fallback(
    body: &str,
    address: &str,
    pages: &std::collections::HashMap<String, String>,
    structured: Option<output::JsonOutput>,
) -> Result<String> {
    let body = doc::rewrite_doc_links(body, pages);
    Ok(match structured {
        Some(output) => output.format(&serde_json::Value::Array(Vec::new()))?,
        None => {
            let mut out = String::new();
            for line in body.lines().take(MAX_FALLBACK_LINES) {
                out.push_str(line);
                out.push('\n');
            }
            let remaining = body.lines().count().saturating_sub(MAX_FALLBACK_LINES);
            if remaining > 0 {
                let more = if remaining == 1 {
                    "1 more line".to_owned()
                } else {
                    format!("{remaining} more lines")
                };
                out.push_str(&format!(
                    "... {more}; use `doc fetch {address}` to read the full page.\n"
                ));
            }
            out
        }
    })
}

pub(super) fn list(
    tree: &doc::DocTree,
    args: DocListArgs,
    resolver: doc::BodyFetcher<'_>,
) -> Result<String> {
    let structured =
        output::JsonOutput::new(DOC_LIST_FIELDS, args.json.json, args.json.jq, "doc ls")?;
    let pages = doc::page_urls(tree);
    let records: Vec<Record> = match args.reference.as_deref() {
        None => tree
            .categories
            .iter()
            .enumerate()
            .map(|(index, category)| Record {
                index: (index + 1).to_string(),
                name: category.title.clone(),
                kind: "dir",
                url: String::new(),
                uri: String::new(),
                desc: category.slug.clone(),
            })
            .collect(),
        Some(path) => {
            let doc_path = doc::parse_doc_path(path)?;
            let located = doc::resolve_node(tree, &doc_path, resolver)?;
            match located.kind {
                doc::DocKind::Dir => located.children.iter().map(Record::from_child).collect(),
                doc::DocKind::Page => {
                    let (outline, body) = doc::page_outline(&located.url, resolver)?;
                    // No headings at all, or only a bare title with no
                    // sub-headings: nothing to browse, so fall back to the
                    // page body itself (truncated) instead of an empty list.
                    match outline {
                        Some(root) if root.has_children() => root
                            .children
                            .iter()
                            .enumerate()
                            .map(|(index, child)| Record {
                                index: format!("{}#{}", located.address, index + 1),
                                name: child.title.clone(),
                                kind: if child.has_children() { "dir" } else { "page" },
                                url: String::new(),
                                uri: String::new(),
                                desc: String::new(),
                            })
                            .collect(),
                        _ => {
                            return page_fallback(&body, &located.address, &pages, structured);
                        }
                    }
                }
                doc::DocKind::Outline => {
                    if located.children.is_empty() {
                        // No sub-headings: nothing to browse, so fall back to
                        // the section body itself (truncated) instead of an
                        // empty list.
                        return page_fallback(
                            located.slice.as_deref().unwrap_or_default(),
                            &located.address,
                            &pages,
                            structured,
                        );
                    }
                    located.children.iter().map(Record::from_child).collect()
                }
            }
        }
    };
    render_doc_records(&records, structured)
}

pub(super) fn print_tree(tree: &doc::DocTree, args: DocTreeArgs, context: &Context) -> Result<()> {
    let structured =
        output::JsonOutput::new(DOC_LIST_FIELDS, args.json.json, args.json.jq, "doc tree")?;
    let entries = match args.reference.as_deref() {
        Some(reference) => {
            let doc_path = doc::parse_doc_path(reference)?;
            let mut resolver = |url: &str| {
                doc::fetch_page(url, context.verbose, false, &|url, verbose| {
                    context.fetch_text(url, verbose)
                })
            };
            doc::resolved_subtree_entries(tree, &doc_path, args.depth, &mut resolver)?
        }
        None => {
            let mut entries = Vec::new();
            for (index, category) in tree.categories.iter().enumerate() {
                entries.extend(doc::subtree_entries(
                    &category.tree,
                    &(index + 1).to_string(),
                    args.depth,
                ));
            }
            entries
        }
    };
    match structured {
        Some(output) => {
            let records: Vec<Record> = entries.into_iter().map(Record::from_entry).collect();
            output::result(output.format(&serde_json::to_value(&records)?)?);
        }
        None => {
            if entries.is_empty() {
                output::warning(context, "no documentation categories available");
                return Ok(());
            }
            for entry in &entries {
                let indent = "  ".repeat(entry.level - 1);
                print_plain_line(&indent, &entry.address, &entry.name, entry.kind);
            }
        }
    }
    Ok(())
}

/// One `full-id  name(/)` line. Directory-tree dirs are marked by a trailing
/// slash; page-outline ids (which contain `#`) never carry a trailing marker.
fn plain_line(indent: &str, index: &str, name: &str, kind: &str) -> String {
    // Directory-tree dirs (numeric addresses) get a trailing slash; outline
    // sections keep their `#`-shaped id and never carry the marker even when
    // they have sub-sections.
    let suffix = if kind == "dir" && !index.contains('#') {
        "/"
    } else {
        ""
    };
    format!("{indent}{index}  {name}{suffix}")
}

fn print_plain_line(indent: &str, index: &str, name: &str, kind: &str) {
    output::result_line(plain_line(indent, index, name, kind));
}

#[cfg(test)]
mod tests {
    use super::super::testing::{ALIAS_BODY, alias_tree, resolver, tree};
    use super::*;
    use crate::cli::JsonArgs;

    #[test]
    fn the_body_fallback_rewrites_the_official_browser_alias() {
        // Browsing shares `doc::rewrite_doc_links` and the same catalog-derived
        // page map as fetching, so the browser route must shorten here too.
        let pages = doc::page_urls(&alias_tree());
        let output = page_fallback(ALIAS_BODY, "apidiff-7003", &pages, None).unwrap();
        assert_eq!(
            output,
            "# API变更清单\n\n参见[API变更清单](hapx://apidiff-7003)接口变化。\n"
        );
    }

    #[test]
    fn plain_line_marks_directories_with_a_trailing_slash() {
        assert_eq!(plain_line("", "1.1", "构建", "dir"), "1.1  构建/");
        assert_eq!(plain_line("", "1.2", "安装", "page"), "1.2  安装");
        assert_eq!(plain_line("  ", "1.2.1", "签名", "page"), "  1.2.1  签名");
        // Outline-layer ids (containing `#`) never get a trailing marker, even
        // when the section has sub-headings (kind "dir").
        assert_eq!(
            plain_line("", "4.2.1.2#1", "入门", "dir"),
            "4.2.1.2#1  入门"
        );
    }

    #[test]
    fn list_lists_a_pages_outline_and_drills_into_sections() {
        let tree = tree();
        let mut resolver = resolver();
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1".to_owned()),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "install#1  前置条件\ninstall#2  安装步骤\n");
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1#1".to_owned()),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "## 前置条件\ncond text\n");
    }

    #[test]
    fn list_falls_back_to_a_section_without_sub_headings() {
        let tree = tree();
        let mut resolver = resolver();
        // A leaf outline section prints its own slice (heading included), with
        // a fetch pointer only when the slice is long enough to truncate.
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1#2".to_owned()),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "## 安装步骤\nstep text\n");

        // A long section truncates like a long heading-less page, pointing at
        // the same section id.
        let body = "# 安装\n\n## 长章\n\n".to_owned()
            + &(1..=25)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
            + "\n";
        let mut long_body = |_: &str| Ok(body.clone());
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1#1".to_owned()),
                json: JsonArgs::default(),
            },
            &mut long_body,
        )
        .unwrap();
        // Slice is `## 长章\n\nline 1..25` (27 lines); 20 fit, 7 remain.
        assert!(output.starts_with("## 长章\n\nline 1\n"));
        assert!(output.contains("line 18\n"));
        assert!(!output.contains("line 19"));
        assert!(
            output
                .ends_with("... 7 more lines; use `doc fetch install#1` to read the full page.\n")
        );

        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1#1".to_owned()),
                json: JsonArgs {
                    json: true,
                    jq: None,
                },
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "[]\n");
    }

    #[test]
    fn list_falls_back_to_the_body_of_a_heading_less_page() {
        let tree = tree();
        let mut resolver = |_: &str| Ok("只是段落，没有标题。\n".to_owned());
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1".to_owned()),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "只是段落，没有标题。\n");
    }

    #[test]
    fn list_falls_back_to_the_body_of_a_single_title_page() {
        let tree = tree();
        let body = "# 打包测试\n\n只有正文，没有任何二级标题。\n";
        let mut resolver = |_: &str| Ok(body.to_owned());
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1".to_owned()),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, body);
        assert!(!output.contains("more lines"));
    }

    #[test]
    fn list_truncates_a_long_heading_less_page_with_a_fetch_hint() {
        let tree = tree();
        let body = (1..=25)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut resolver = |_: &str| Ok(body.clone());
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1".to_owned()),
                json: JsonArgs::default(),
            },
            &mut resolver,
        )
        .unwrap();
        assert!(output.starts_with("line 1\n"));
        assert!(output.contains("line 20\n"));
        assert!(!output.contains("line 21"));
        assert!(
            output.ends_with("... 5 more lines; use `doc fetch install` to read the full page.\n")
        );
    }

    #[test]
    fn list_keeps_an_empty_json_list_for_heading_less_pages() {
        let tree = tree();
        let mut resolver = |_: &str| Ok("只是段落，没有标题。\n".to_owned());
        let output = list(
            &tree,
            DocListArgs {
                reference: Some("1.1".to_owned()),
                json: JsonArgs {
                    json: true,
                    jq: None,
                },
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(output, "[]\n");
    }
}
