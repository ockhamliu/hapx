use crate::model::Node;
use crate::parse::Item;

/// Build a directory tree from the page bullets of one collection index.
///
/// Each bullet's breadcrumb title is split on `-` into a path of segments:
/// intermediate segments become directories, the final segment becomes a page
/// carrying the URL and description. Bullets are inserted in document order, so
/// sibling order is stable (collection files are already ordered).
///
/// Deduplication: two bullets with the same leaf name *and* the same URL under
/// the same parent collapse into one node. A leaf name shared by different URLs
/// (many collections have several "概述" / "FAQ" pages) is legal and kept once
/// per URL.
///
/// > Known limitation (v1): a leaf title that itself contains `-`, e.g.
/// > "AppGallery Connect-应用开发准备", is split like any other breadcrumb and
/// > gains an extra nesting level. Accepted by design for now.
///
/// `title` names the wrapper root when a collection has several distinct
/// top-level breadcrumb segments; homogeneous collections use their single
/// top-level segment directly instead.
pub fn build_tree(items: &[Item], title: &str) -> Node {
    let mut top: Vec<Node> = Vec::new();
    for item in items {
        let path: Vec<&str> = item.title.split('-').map(str::trim).collect();
        if path.is_empty() {
            continue;
        }
        insert(&mut top, &path, &item.url, &item.desc);
    }
    match top.len() {
        // Empty collection: fall back to an empty directory root.
        0 => Node::dir(""),
        // One top-level segment: use it directly as the tree root, so
        // `tree.name` is the first breadcrumb segment (e.g. "指南").
        1 => top.pop().expect("top has exactly one element"),
        // Several distinct top-level segments in one collection are rare; keep
        // them as independent sub-trees under a root named after the category
        // title, so the wrapper name stays informative without duplicating the
        // first segment.
        _ => Node::Dir {
            name: title.to_owned(),
            children: top,
        },
    }
}

fn insert(nodes: &mut Vec<Node>, path: &[&str], url: &str, desc: &str) {
    let Some((head, rest)) = path.split_first() else {
        return;
    };
    if rest.is_empty() {
        // Leaf: keep unless an identical name + URL page already exists.
        let already_present = nodes.iter().any(|n| {
            matches!(n, Node::Page { name, url: existing, .. } if name == head && existing == url)
        });
        if !already_present {
            nodes.push(Node::page(*head, url.to_owned(), desc.to_owned()));
        }
        return;
    }
    let index = match nodes
        .iter()
        .position(|n| matches!(n, Node::Dir { name, .. } if name == *head))
    {
        Some(i) => i,
        None => {
            nodes.push(Node::dir(*head));
            nodes.len() - 1
        }
    };
    if let Node::Dir { children, .. } = &mut nodes[index] {
        insert(children, rest, url, desc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, url: &str, desc: &str) -> Item {
        Item {
            title: title.to_owned(),
            url: url.to_owned(),
            desc: desc.to_owned(),
        }
    }

    #[test]
    fn builds_nested_tree_with_stable_order() {
        let items = vec![
            item("指南-基础入门-a", "https://example/a.md", "A"),
            item("指南-基础入门-b", "https://example/b.md", "B"),
        ];
        let tree = build_tree(&items, "Getting Started");
        let Node::Dir { name, children } = &tree else {
            panic!("root must be a dir");
        };
        assert_eq!(name, "指南");
        assert_eq!(children.len(), 1);
        let Node::Dir { name, children } = &children[0] else {
            panic!("second level must be a dir");
        };
        assert_eq!(name, "基础入门");
        assert_eq!(
            children.iter().map(Node::name).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn deduplicates_identical_name_and_url() {
        let items = vec![
            item("指南-x-p", "https://example/p.md", "first"),
            item("指南-x-p", "https://example/p.md", "duplicate"),
        ];
        let tree = build_tree(&items, "Getting Started");
        let Node::Dir { children, .. } = &tree else {
            panic!("root must be a dir")
        };
        // Root "指南" contains dir "x", which holds the single deduplicated page.
        let Node::Dir { children, .. } = &children[0] else {
            panic!("second level must be a dir")
        };
        assert_eq!(children.len(), 1, "duplicate leaf must collapse to one");
    }

    #[test]
    fn keeps_same_name_leaves_with_different_urls() {
        let items = vec![
            item("指南-x-概述", "https://example/overview.md", "one"),
            item("指南-x-概述", "https://example/faq.md", "two"),
        ];
        let tree = build_tree(&items, "Getting Started");
        // Path is relative to the tree root's children: root is "指南".
        let bottom = bottom_dir(&tree, &["x"]);
        assert_eq!(bottom.len(), 2);
        assert_eq!(
            bottom.iter().map(Node::name).collect::<Vec<_>>(),
            vec!["概述", "概述"]
        );
    }

    #[test]
    fn wraps_multiple_top_level_segments_in_a_root() {
        let items = vec![
            item("应用分发-manage-account", "https://example/account.md", ""),
            item("指南-基础入门-intro", "https://example/intro.md", ""),
        ];
        let tree = build_tree(&items, "Getting Started");
        // Multi-root collections are wrapped in a node named after the category
        // title; the top-level segments stay as independent sub-trees.
        assert_eq!(tree.name(), "Getting Started");
        let Node::Dir { children, .. } = &tree else {
            panic!("root must be a dir")
        };
        assert_eq!(
            children.iter().map(Node::name).collect::<Vec<_>>(),
            vec!["应用分发", "指南"]
        );
    }

    #[test]
    fn leaf_title_containing_dash_gains_an_extra_level() {
        // Documented v1 limitation: "AppGallery Connect-应用开发准备" is split
        // on every `-`, so it produces an extra "AppGallery Connect" level.
        let items = vec![item(
            "指南-cat-AppGallery Connect-应用开发准备",
            "https://example/agc.md",
            "",
        )];
        let tree = build_tree(&items, "Getting Started");
        // Path is relative to the tree root's children: root is "指南".
        let bottom = bottom_dir(&tree, &["cat", "AppGallery Connect"]);
        assert_eq!(
            bottom.iter().map(Node::name).collect::<Vec<_>>(),
            vec!["应用开发准备"]
        );
    }

    // Walk a path of directory segments from the tree root's children.
    // The caller omits the top-level segment (the tree root's own name).
    fn bottom_dir<'a>(tree: &'a Node, path: &[&str]) -> &'a Vec<Node> {
        let mut current = tree;
        for segment in path {
            let Node::Dir { children, .. } = current else {
                panic!("expected a dir along {path:?}");
            };
            let Some(next) = children.iter().find(|n| n.name() == *segment) else {
                panic!("missing dir `{segment}` in {path:?}");
            };
            current = next;
        }
        match current {
            Node::Dir { children, .. } => children,
            Node::Page { .. } => panic!("expected a dir, found a page"),
        }
    }
}
