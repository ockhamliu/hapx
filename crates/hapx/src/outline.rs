//! Markdown page outline parsing.
//!
//! A page body is turned into a heading tree (`OutlineNode`) that mirrors the
//! directory tree, so `doc ls`/`doc fetch` can drill into a single page the
//! way they drill into directories. `#` headings are treated as the article
//! title (the tree root); `##` and deeper headings become sections under it.
//!
//! Each node carries the raw markdown slice of the body it covers (from its
//! own heading up to the next same-or-higher-level heading), so `doc fetch`
//! can print exactly the markdown of one section without re-rendering it.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};

/// One node of a page's outline tree, built from heading events.
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineNode {
    /// The heading text with inline markup (links, code) reduced to plain text.
    pub title: String,
    /// The heading level (1-6).
    pub level: usize,
    /// The raw markdown of the body from this heading up to the next
    /// same-or-higher-level heading (sub-sections included).
    pub slice: String,
    /// Child sections.
    pub children: Vec<OutlineNode>,
    /// Byte range in the original Markdown. Kept internally so indexing never
    /// has to rediscover a child boundary by searching for repeated text.
    start: usize,
    end: usize,
}

/// One independently searchable section and the code blocks it owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSection {
    pub outline_path: String,
    pub heading_path: String,
    pub prose: String,
    pub code_blocks: Vec<SearchCodeBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchCodeBlock {
    pub language: String,
    pub code: String,
}

impl OutlineNode {
    /// Whether this section can be drilled into further.
    pub fn has_children(&self) -> bool {
        !self.children.is_empty()
    }
}

/// A raw heading captured from the event stream, before tree assembly.
struct Heading {
    level: usize,
    /// Byte offset in the body where the heading (the leading `#`s) begins.
    start: usize,
    title: String,
}

/// Parse `body` into an outline tree rooted at the article title.
///
/// Returns `None` when the body contains no headings at all (a plain-text
/// page without an outline).
pub fn parse_outline(body: &str) -> Option<OutlineNode> {
    let headings = collect_headings(body);
    if headings.is_empty() {
        return None;
    }
    Some(build_tree(body, &headings))
}

/// Split a Markdown page into exclusive heading sections for indexing.
/// Child section bodies are not repeated in their parents, and fenced or
/// indented code blocks are returned separately from prose.
pub fn search_sections(body: &str) -> Vec<SearchSection> {
    let Some(root) = parse_outline(body) else {
        let (prose, code_blocks) = split_code_blocks(body);
        return vec![SearchSection {
            outline_path: String::new(),
            heading_path: String::new(),
            prose,
            code_blocks,
        }];
    };
    let mut sections = Vec::new();
    collect_search_sections(&root, "", &[], &mut sections);
    sections
}

fn collect_search_sections(
    node: &OutlineNode,
    outline_path: &str,
    ancestors: &[String],
    sections: &mut Vec<SearchSection>,
) {
    let exclusive_end = node
        .children
        .first()
        .map(|child| child.start.saturating_sub(node.start))
        .unwrap_or_else(|| node.end.saturating_sub(node.start))
        .min(node.slice.len());
    let exclusive = node.slice[..exclusive_end].trim_end();
    let (prose, code_blocks) = split_code_blocks(exclusive);
    let mut heading_parts = ancestors.to_vec();
    if !node.title.is_empty() {
        heading_parts.push(node.title.clone());
    }
    sections.push(SearchSection {
        outline_path: outline_path.to_owned(),
        heading_path: heading_parts.join(" > "),
        prose,
        code_blocks,
    });
    for (index, child) in node.children.iter().enumerate() {
        let child_path = if outline_path.is_empty() {
            format!("#{}", index + 1)
        } else {
            format!("{outline_path}.{}", index + 1)
        };
        collect_search_sections(child, &child_path, &heading_parts, sections);
    }
}

fn split_code_blocks(markdown: &str) -> (String, Vec<SearchCodeBlock>) {
    let mut code_blocks = Vec::new();
    let mut ranges = Vec::new();
    let mut current: Option<(usize, String, String)> = None;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match kind {
                    pulldown_cmark::CodeBlockKind::Indented => String::new(),
                    pulldown_cmark::CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                };
                current = Some((range.start, language, String::new()));
            }
            Event::Text(text) => {
                if let Some((_, _, code)) = &mut current {
                    code.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((start, language, code)) = current.take() {
                    ranges.push(start..range.end);
                    code_blocks.push(SearchCodeBlock { language, code });
                }
            }
            _ => {}
        }
    }
    let mut prose = String::with_capacity(markdown.len());
    let mut cursor = 0;
    for range in ranges {
        prose.push_str(&markdown[cursor..range.start]);
        cursor = range.end;
    }
    prose.push_str(&markdown[cursor..]);
    (prose.trim().to_owned(), code_blocks)
}

/// Walk the event stream, recording each heading's level, byte offset, and
/// plain-text title. Inline code and visible link/image labels are kept while
/// Markdown destinations and markup are naturally omitted by the event stream.
fn collect_headings(body: &str) -> Vec<Heading> {
    let mut headings: Vec<Heading> = Vec::new();
    let mut current: Option<usize> = None;
    for (event, range) in Parser::new(body).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let index = headings.len();
                headings.push(Heading {
                    level: level as usize,
                    start: range.start,
                    title: String::new(),
                });
                current = Some(index);
            }
            Event::End(TagEnd::Heading(_)) => current = None,
            Event::Text(text) => {
                if let Some(index) = current {
                    headings[index].title.push_str(&text);
                }
            }
            Event::Code(text) => {
                if let Some(index) = current {
                    headings[index].title.push_str(&text);
                }
            }
            _ => {}
        }
    }
    headings
}

/// Compute each heading's raw markdown slice, then assemble the tree with
/// level merging.
fn build_tree(body: &str, headings: &[Heading]) -> OutlineNode {
    // A node's slice runs from its own heading up to the next heading of the
    // same or a shallower level (or the end of the body), keeping every
    // sub-section inside its parent's slice.
    let mut bounds: Vec<(usize, usize)> = headings
        .iter()
        .map(|h| {
            let end = headings
                .iter()
                .skip_while(|candidate| candidate.start <= h.start)
                .find(|candidate| candidate.level <= h.level)
                .map(|candidate| candidate.start)
                .unwrap_or(body.len());
            (h.start, end)
        })
        .collect();

    // The root is the first `#` heading when present, otherwise a synthetic
    // root covering the whole body. Deeper headings hang off the nearest
    // preceding heading with a smaller level, so skipped levels merge up.
    let first = &headings[0];
    let synthetic_root =
        first.level != 1 || headings.iter().skip(1).any(|heading| heading.level == 1);
    let mut raws: Vec<RawNode> = vec![if synthetic_root {
        RawNode {
            title: String::new(),
            level: 0,
            slice: body.to_owned(),
            children: Vec::new(),
            start: 0,
            end: body.len(),
        }
    } else {
        let (start, end) = bounds[0];
        RawNode {
            title: first.title.clone(),
            level: 1,
            slice: body[start..end].trim_end().to_owned(),
            children: Vec::new(),
            start,
            end,
        }
    }];

    // Attach every real heading under the nearest preceding heading with a
    // smaller level (the root is never popped).
    let mut stack: Vec<usize> = vec![0];
    for i in 0..headings.len() {
        if i == 0 && !synthetic_root {
            continue;
        }
        while stack.len() > 1 && raws[*stack.last().unwrap()].level >= headings[i].level {
            stack.pop();
        }
        let parent = *stack.last().unwrap();
        let index = raws.len();
        raws[parent].children.push(index);
        let (start, end) = std::mem::take(&mut bounds[i]);
        raws.push(RawNode {
            title: headings[i].title.clone(),
            level: headings[i].level,
            slice: body[start..end].trim_end().to_owned(),
            children: Vec::new(),
            start,
            end,
        });
        stack.push(index);
    }

    assemble(&raws, 0)
}

/// Intermediate node that keeps child indices so the tree can be assembled
/// after parent links are computed against the full slice vector.
struct RawNode {
    title: String,
    level: usize,
    slice: String,
    children: Vec<usize>,
    start: usize,
    end: usize,
}

/// Turn the flat raw nodes into nested `OutlineNode`s.
fn assemble(raws: &[RawNode], index: usize) -> OutlineNode {
    let raw = &raws[index];
    OutlineNode {
        title: raw.title.clone(),
        level: raw.level,
        slice: raw.slice.clone(),
        start: raw.start,
        end: raw.end,
        children: raw
            .children
            .iter()
            .map(|&child| assemble(raws, child))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_nested_levels_with_parent_slices() {
        let body =
            "# 入门\n前导段\n\n## 安装\n安装正文\n\n### 签名\n签名正文\n\n## 构建\n构建正文\n";
        let root = parse_outline(body).unwrap();
        assert_eq!(root.title, "入门");
        assert_eq!(root.level, 1);
        // Root slice covers the whole body (no shallower heading follows).
        assert_eq!(root.slice, body.trim_end());

        assert_eq!(root.children.len(), 2);
        let install = &root.children[0];
        assert_eq!(install.title, "安装");
        assert_eq!(install.level, 2);
        // The parent slice includes the child section (title and body).
        assert!(install.slice.contains("安装正文"));
        assert!(install.slice.contains("### 签名"));
        assert!(install.slice.contains("签名正文"));
        assert_eq!(install.children.len(), 1);
        assert_eq!(install.children[0].title, "签名");
        assert_eq!(install.children[0].slice, "### 签名\n签名正文");

        assert_eq!(root.children[1].title, "构建");
        assert!(!root.children[1].has_children());
    }

    #[test]
    fn merges_skipped_levels_under_the_nearest_shallower_heading() {
        // `####` after `##` hangs under the `##`, not under a missing `###`.
        let body = "## A\n甲\n\n#### a1\n甲一\n\n#### a2\n甲二\n\n## B\n乙\n";
        let root = parse_outline(body).unwrap();
        assert_eq!(root.title, "");
        assert_eq!(root.children.len(), 2);
        let a = &root.children[0];
        assert_eq!(a.title, "A");
        assert_eq!(a.children.len(), 2);
        assert_eq!(a.children[0].title, "a1");
        assert_eq!(a.children[1].title, "a2");
        // a1's slice ends at the next heading of level <= 4 (a2).
        assert_eq!(a.children[0].slice, "#### a1\n甲一");
        // A's slice covers both sub-sections and stops at B.
        assert!(!a.slice.contains("## B"));
        assert!(a.slice.contains("#### a1"));
        assert!(a.slice.contains("#### a2"));
        assert_eq!(root.children[1].title, "B");
    }

    #[test]
    fn extracts_visible_text_from_inline_markup() {
        let body = "# 入门[链接](https://x) 与 `代码`\n正文\n";
        let root = parse_outline(body).unwrap();
        assert_eq!(root.title, "入门链接 与 代码");
    }

    #[test]
    fn plain_text_without_headings_yields_no_outline() {
        assert!(parse_outline("只是普通段落，没有标题。\n\n也没有任何 # 开头。\n").is_none());
        assert!(parse_outline("").is_none());
    }

    #[test]
    fn headings_without_a_level_one_have_a_synthetic_root() {
        let body = "## 第一节\n内容一\n\n### 子节\n内容子\n";
        let root = parse_outline(body).unwrap();
        assert_eq!(root.title, "");
        assert_eq!(root.children.len(), 1);
        assert_eq!(root.children[0].title, "第一节");
    }

    #[test]
    fn search_sections_exclude_child_text_and_separate_code() {
        let body = "# 页面\n简介\n\n```arkts\nconst root = 1;\n```\n\n## 配置\n配置正文\n\n### 参数\n参数正文\n";
        let sections = search_sections(body);

        assert_eq!(sections.len(), 3);
        assert_eq!(sections[0].outline_path, "");
        assert_eq!(sections[0].heading_path, "页面");
        assert!(sections[0].prose.contains("简介"));
        assert!(!sections[0].prose.contains("配置正文"));
        assert_eq!(sections[0].code_blocks[0].language, "arkts");
        assert_eq!(sections[0].code_blocks[0].code, "const root = 1;\n");
        assert_eq!(sections[1].outline_path, "#1");
        assert_eq!(sections[1].heading_path, "页面 > 配置");
        assert!(!sections[1].prose.contains("参数正文"));
        assert_eq!(sections[2].outline_path, "#1.1");
    }

    #[test]
    fn headingless_pages_still_split_code_from_prose() {
        let sections = search_sections("说明\n\n    let value = 1;\n");

        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].prose, "说明");
        assert_eq!(sections[0].code_blocks[0].language, "");
        assert_eq!(sections[0].code_blocks[0].code, "let value = 1;\n");
    }

    #[test]
    fn repeated_child_text_does_not_move_the_section_boundary() {
        let body = "# 页面\n```md\n## 子节\n正文\n```\n\n## 子节\n正文\n";
        let sections = search_sections(body);

        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].code_blocks[0].code, "## 子节\n正文\n");
        assert_eq!(sections[1].heading_path, "页面 > 子节");
    }

    #[test]
    fn indexes_additional_level_one_headings() {
        let sections = search_sections("# 第一页\n甲\n\n# 第二页\n乙\n\n## 子节\n丙\n");

        assert_eq!(sections.len(), 4);
        assert_eq!(sections[1].heading_path, "第一页");
        assert_eq!(sections[2].heading_path, "第二页");
        assert!(sections[2].prose.contains('乙'));
        assert_eq!(sections[3].heading_path, "第二页 > 子节");
    }
}
