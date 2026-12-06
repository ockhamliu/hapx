//! Parsing and CST-shape helpers.
//!
//! These answer the questions a syntax test asks of a parse: which kinds occur
//! and in what order, what text a node covers, whether the source is clean.
//! Walkers are pre-order and depth-first, so the returned order is the
//! document order of the tree.
//!
//! [`parse_arkts`] uses the ArkTS profile ([`ParseConfig::arkts`]); callers
//! that want a different profile call `parse_with_config` directly instead of
//! growing a second local wrapper.

use arkts_lsp::syntax::{
    GreenElement, GreenNode, ParseConfig, ParseOutput, SyntaxKind, parse, parse_with_config,
};

/// Parse `source` with the ArkTS profile.
pub fn parse_arkts(source: &str) -> ParseOutput {
    parse_with_config(source, ParseConfig::arkts())
}

/// Parse `source` with the default profile.
pub fn parse_default(source: &str) -> ParseOutput {
    parse(source)
}

/// `"<start>..<end> <kind> <message>"` for every syntax error, in order.
pub fn syntax_errors(parsed: &ParseOutput) -> Vec<String> {
    parsed
        .errors
        .iter()
        .map(|error| {
            format!(
                "{} {}..{} {}",
                error
                    .kind
                    .map_or_else(|| "-".to_string(), |kind| format!("{kind:?}")),
                u32::from(error.range.start()),
                u32::from(error.range.end()),
                error.message
            )
        })
        .collect()
}

/// [`syntax_errors`] of `source` parsed with the **default** profile.
///
/// The default profile, not the ArkTS profile: every caller of this helper
/// pairs it with the default-profile `parse`, and switching it to the ArkTS
/// profile would silently change which errors a caller sees.
pub fn errors_of(source: &str) -> Vec<String> {
    syntax_errors(&parse_default(source))
}

/// Parse `source` and assert it is lossless and error-free; return the CST.
pub fn assert_clean(source: &str) -> GreenNode {
    let parsed = parse(source);
    assert_eq!(parsed.green.text(), source);
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    parsed.green
}

/// Text of every node of `kind` under `root`, in pre-order.
pub fn node_texts(root: &GreenNode, kind: SyntaxKind) -> Vec<String> {
    fn collect(node: &GreenNode, kind: SyntaxKind, texts: &mut Vec<String>) {
        if node.kind() == kind {
            texts.push(node.text());
        }
        for child in node.children() {
            if let GreenElement::Node(child) = child {
                collect(&child, kind, texts);
            }
        }
    }
    let mut texts = Vec::new();
    collect(root, kind, &mut texts);
    texts
}

/// Number of nodes of `kind` under `root` (including `root` itself).
pub fn count_kind(root: &GreenNode, kind: SyntaxKind) -> usize {
    let mut count = usize::from(root.kind() == kind);
    for child in root.children() {
        if let GreenElement::Node(child) = child {
            count += count_kind(&child, kind);
        }
    }
    count
}

/// First node of `kind` under `root`, in pre-order.
pub fn find_node(root: &GreenNode, kind: SyntaxKind) -> Option<GreenNode> {
    if root.kind() == kind {
        return Some(root.clone());
    }
    root.children().into_iter().find_map(|child| match child {
        GreenElement::Node(node) => find_node(&node, kind),
        GreenElement::Token(_) => None,
    })
}

/// Kinds of the direct node children of `root`, in order.
pub fn root_child_kinds(root: &GreenNode) -> Vec<SyntaxKind> {
    root.children()
        .into_iter()
        .filter_map(|child| match child {
            GreenElement::Node(node) => Some(node.kind()),
            GreenElement::Token(_) => None,
        })
        .collect()
}

/// A stable, comparable string for the whole CST under `root`.
///
/// Nodes contribute `kind\u{1}`; tokens contribute `kind\u{1}text\u{2}`; every
/// node closes with `\u{3}`. Two trees are structurally identical for test
/// purposes exactly when their fingerprints are equal.
pub fn fingerprint(root: &GreenNode) -> String {
    fn walk(node: &GreenNode, out: &mut String) {
        out.push_str(&format!("{:?}\u{1}", node.kind()));
        for child in node.children() {
            match child {
                GreenElement::Node(child) => walk(&child, out),
                GreenElement::Token(token) => {
                    out.push_str(&format!("{:?}\u{1}{:?}\u{2}", token.kind(), token.text()));
                }
            }
        }
        out.push('\u{3}');
    }
    let mut out = String::new();
    walk(root, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walkers_visit_in_pre_order_and_agree_on_children() {
        let parsed = assert_clean("class A { m() {} }");
        let kinds = root_child_kinds(&parsed);
        assert!(!kinds.is_empty());
        assert!(count_kind(&parsed, kinds[0]) >= 1);
        assert!(find_node(&parsed, kinds[0]).is_some());
        assert_eq!(
            node_texts(&parsed, kinds[0]).len(),
            count_kind(&parsed, kinds[0])
        );
    }

    #[test]
    fn fingerprint_is_stable_for_equal_sources() {
        let first = fingerprint(&assert_clean("const a = 1;"));
        let second = fingerprint(&assert_clean("const a = 1;"));
        let other = fingerprint(&assert_clean("const b = 2;"));
        assert_eq!(first, second);
        assert_ne!(first, other);
    }

    #[test]
    fn errors_of_reports_a_broken_source() {
        assert!(errors_of("class {").iter().any(|line| !line.is_empty()));
        assert!(errors_of("class A {}").is_empty());
    }
}
