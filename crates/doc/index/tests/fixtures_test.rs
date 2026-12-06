use index::{
    model::{Category, DocTree, Node},
    parse::{parse_collection, parse_root},
    tree::build_tree,
};

const ROOT: &str = include_str!("fixtures/root.txt");
const GETTING_STARTED: &str = include_str!("fixtures/docs-getting-started.txt");
const CAPABILITIES: &str = include_str!("fixtures/docs-capabilities.txt");

fn dir_children(node: &Node) -> &[Node] {
    match node {
        Node::Dir { children, .. } => children,
        Node::Page { .. } => panic!("expected a dir node"),
    }
}

fn find_child<'a>(node: &'a Node, name: &str) -> &'a Node {
    dir_children(node)
        .iter()
        .find(|child| child.name() == name)
        .unwrap_or_else(|| panic!("missing child `{name}`"))
}

fn descend<'a>(node: &'a Node, path: &[&str]) -> &'a Node {
    path.iter()
        .fold(node, |acc, segment| find_child(acc, segment))
}

#[test]
fn root_index_parses_two_categories() {
    let categories = parse_root(ROOT).unwrap();
    assert_eq!(categories.len(), 2);
    assert_eq!(categories[0].title, "Getting Started");
    assert_eq!(
        categories[0].url,
        "https://docs.example.test/llms/docs-getting-started.txt"
    );
    assert_eq!(
        categories[0].desc,
        "Getting Started provides synthetic onboarding material."
    );
    assert_eq!(categories[1].title, "Capabilities");
}

#[test]
fn collection_update_time_is_kept_raw() {
    for (text, expected) in [
        (GETTING_STARTED, "2026-08-25T18:02:19.637644503Z"),
        (CAPABILITIES, "2026-08-25T18:02:19.637644503Z"),
    ] {
        let collection = parse_collection(text).unwrap();
        assert_eq!(collection.updated.as_deref(), Some(expected));
    }
}

#[test]
fn capabilities_tree_keeps_same_name_leaves_and_descriptions() {
    let collection = parse_collection(CAPABILITIES).unwrap();
    let tree = build_tree(&collection.items, "Capabilities");

    // Root is the first breadcrumb segment.
    assert_eq!(tree.name(), "Guide");

    // Both "Overview" leaves (different URLs) must survive under Model.
    let model = descend(&tree, &["Basics", "Platform", "Model"]);
    let leaves: Vec<_> = dir_children(model)
        .iter()
        .filter(|child| child.name() == "Overview")
        .map(|leaf| match leaf {
            Node::Page { url, desc, .. } => (url.as_str(), desc.as_str()),
            Node::Dir { .. } => panic!("Overview must be a page"),
        })
        .collect();
    assert_eq!(leaves.len(), 2);

    // URL and description of the first leaf.
    let overview = descend(&tree, &["Basics", "Platform", "Model", "Overview"]);
    match overview {
        Node::Page { url, desc, .. } => {
            assert_eq!(
                url,
                "https://docs.example.test/guide/basics/platform/model-overview.md"
            );
            assert_eq!(desc, "Model overview");
        }
        Node::Dir { .. } => panic!("expected a page"),
    }

    // A sibling dir at the top level.
    let icon_size = descend(&tree, &["Design", "Icons", "Size"]);
    assert!(matches!(icon_size, Node::Page { url, .. } if url.ends_with("icon-size.md")));
}

#[test]
fn getting_started_deduplicates_and_keeps_empty_desc() {
    let collection = parse_collection(GETTING_STARTED).unwrap();
    let tree = build_tree(&collection.items, "Getting Started");

    // Duplicated bullet (same breadcrumb + URL) collapses to one page.
    let config_dir = descend(&tree, &["Guide", "Catalog", "Configuration"]);
    assert_eq!(dir_children(config_dir).len(), 1);
    assert!(matches!(
        &config_dir,
        Node::Dir { children, .. } if matches!(&children[0], Node::Page { name, .. } if name == "Config File")
    ));

    // Page with an empty description.
    let resource = descend(&tree, &["Guide", "Catalog", "Resources", "Directory"]);
    assert!(matches!(resource, Node::Page { desc, .. } if desc.is_empty()));

    // A hyphen inside the leaf breadcrumb creates an extra directory level.
    let prep = descend(
        &tree,
        &[
            "Guide",
            "Integrations",
            "Sample Kit",
            "Sample Connect",
            "Setup",
        ],
    );
    assert!(matches!(prep, Node::Page { desc, .. } if desc == "Setup steps"));
}

#[test]
fn getting_started_wraps_multiple_top_level_roots() {
    let collection = parse_collection(GETTING_STARTED).unwrap();
    let tree = build_tree(&collection.items, "Getting Started");

    // This collection contains both "Distribution" and "Guide" top-level segments;
    // the wrapper is named after the category title and both are independent
    // sub-trees under it.
    assert_eq!(tree.name(), "Getting Started");
    let top: Vec<_> = dir_children(&tree).iter().map(Node::name).collect();
    assert_eq!(top, vec!["Distribution", "Guide"]);

    let account = descend(
        &tree,
        &["Distribution", "Sample Connect Setup", "Manage Account"],
    );
    match account {
        Node::Page { url, .. } => {
            assert_eq!(
                url,
                "https://docs.example.test/distribution/sample-connect/manage-account.md"
            );
        }
        Node::Dir { .. } => panic!("expected a page"),
    }
}

#[test]
fn round_trip_model_json_model() {
    let doc = sample_doc();
    let json = serde_json::to_string_pretty(&doc).unwrap();
    let back: DocTree = serde_json::from_str(&json).unwrap();
    assert_eq!(doc, back);

    // A single tree node also round-trips through the untagged enum.
    let tree = &doc.categories[0].tree;
    let node_json = serde_json::to_string(tree).unwrap();
    let node_back: Node = serde_json::from_str(&node_json).unwrap();
    assert_eq!(tree, &node_back);

    // Leaves omit an empty `desc` in the artifact (defaults back on read).
    let page_json = serde_json::to_string(&Node::page("p", "https://example/p.md", "")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&page_json).unwrap();
    assert!(value.get("d").is_none());
    let back: Node = serde_json::from_str(&page_json).unwrap();
    assert_eq!(back, Node::page("p", "https://example/p.md", ""));
}

fn sample_doc() -> DocTree {
    let categories = parse_root(ROOT)
        .unwrap()
        .into_iter()
        .map(|item| {
            let slug = item
                .url
                .rsplit('/')
                .next()
                .unwrap()
                .strip_suffix(".txt")
                .unwrap()
                .to_owned();
            let collection = match slug.as_str() {
                "docs-getting-started" => parse_collection(GETTING_STARTED).unwrap(),
                "docs-capabilities" => parse_collection(CAPABILITIES).unwrap(),
                other => panic!("unexpected fixture slug {other}"),
            };
            Category {
                slug,
                tree: build_tree(&collection.items, &item.title),
                title: item.title,
            }
        })
        .collect();
    DocTree {
        url_base: String::new(),
        categories,
    }
}
