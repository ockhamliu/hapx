use serde::{Deserialize, Serialize};

/// A node in the documentation directory tree.
///
/// `Dir` only carries a name and its children; `Page` is a leaf that may carry
/// a URL and an optional description. The enum is `untagged` so the JSON shape
/// matches the artifact schema exactly. Field names are shortened (`n` name,
/// `k` children, `u` url, `d` desc) to keep the artifact compact.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(untagged)]
pub enum Node {
    Dir {
        #[serde(rename = "n")]
        name: String,
        #[serde(rename = "k")]
        children: Vec<Node>,
    },
    Page {
        #[serde(rename = "n")]
        name: String,
        #[serde(rename = "u")]
        url: String,
        #[serde(rename = "d", default, skip_serializing_if = "String::is_empty")]
        desc: String,
    },
}

impl Node {
    pub fn name(&self) -> &str {
        match self {
            Node::Dir { name, .. } | Node::Page { name, .. } => name,
        }
    }

    pub fn dir(name: impl Into<String>) -> Self {
        Node::Dir {
            name: name.into(),
            children: Vec::new(),
        }
    }

    pub fn page(name: impl Into<String>, url: impl Into<String>, desc: impl Into<String>) -> Self {
        Node::Page {
            name: name.into(),
            url: url.into(),
            desc: desc.into(),
        }
    }
}

/// One top-level category of the doc tree, backed by one collection index.
///
/// Serialized with the short keys `s` (slug), `t` (title), and `r` (tree).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Category {
    /// Collection slug, e.g. `docs-getting-started`.
    #[serde(rename = "s")]
    pub slug: String,
    /// Category title as listed in the root index, e.g. `Getting Started`.
    #[serde(rename = "t")]
    pub title: String,
    /// The page directory for this collection.
    #[serde(rename = "r")]
    pub tree: Node,
}

/// The single-document artifact written by [`crate::sync`].
///
/// Serialized with the short keys `ub` (shared URL base, omitted when empty)
/// and `c` (categories).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DocTree {
    /// Longest common directory prefix of every page URL; page URLs are stored
    /// relative to it (empty when there is no shared prefix).
    #[serde(rename = "ub", default, skip_serializing_if = "String::is_empty")]
    pub url_base: String,
    #[serde(rename = "c")]
    pub categories: Vec<Category>,
}
