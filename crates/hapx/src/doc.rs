//! Documentation catalog: data model, local loading, and navigation by
//! numeric directories or globally unique page ids.
//!
//! Every page has an id: the last path segment of its URL (extensions and
//! fragments stripped), e.g. `.../harmonyos-guides/arkts-x.md` → `arkts-x`.
//! Ids are unique across the catalog (enforced when loading and when the
//! catalog is generated), so a bare id addresses exactly one page. Pages are
//! displayed and referenced as `hapx://<id>` (optionally `#section` for an
//! outline heading); directories keep positional numeric paths because they
//! have no URL and therefore no id.
//!
//! The tree is loaded from the local catalog synced by the documentation commands.

use std::{collections::HashMap, fs, path::Path};

use anyhow::{Context as _, Result, anyhow, bail};
use url::Url;

/// The page id of a documentation URL (last path segment, extensions and
/// query/fragment stripped). See `index::page_id` for the exact rules.
pub use index::page_id;
/// Rejecting `.`/`..` path segments needs the raw URL text: `url::Url`
/// normalizes them away before a path can be inspected. Shared with the
/// catalog build so both sides authenticate the official origin the same way.
use index::raw_path_has_traversal;

#[derive(Debug, Clone, serde::Deserialize)]
pub struct DocTree {
    /// Shared prefix of every stored page URL (empty when URLs are absolute).
    #[serde(rename = "ub", default)]
    pub url_base: String,
    #[serde(rename = "c")]
    pub categories: Vec<Category>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct Category {
    #[serde(rename = "s")]
    pub slug: String,
    #[serde(rename = "t")]
    pub title: String,
    #[serde(rename = "r")]
    pub tree: Node,
}

/// A documentation tree node: either a directory with children or a page with
/// a URL and description. The shape is untagged, matching the artifact
/// schema. Field names are shortened (`n` name, `k` children, `u` url,
/// `d` desc); page URLs may be relative to the document's `url_base` until
/// [`DocTree::load`] expands them.
#[derive(Debug, Clone, serde::Deserialize)]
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
        #[serde(rename = "d", default)]
        desc: String,
    },
}

impl Node {
    pub fn name(&self) -> &str {
        match self {
            Node::Dir { name, .. } | Node::Page { name, .. } => name,
        }
    }

    pub fn is_page(&self) -> bool {
        matches!(self, Node::Page { .. })
    }

    pub fn url(&self) -> &str {
        match self {
            Node::Page { url, .. } => url,
            Node::Dir { .. } => "",
        }
    }

    pub fn desc(&self) -> &str {
        match self {
            Node::Page { desc, .. } => desc,
            Node::Dir { .. } => "",
        }
    }
}

/// A resolved node together with its numeric path.
/// A node and its display address, as resolved by [`DocTree::node_at`] or
/// [`DocTree::node_by_stem`].
#[derive(Debug)]
pub struct NodeRef<'a> {
    pub node: &'a Node,
    pub address: String,
}

/// A direct child of a node, with the child's numeric path.
pub struct ChildRef<'a> {
    pub node: &'a Node,
    pub address: String,
}

/// One line of a rendered subtree.
pub struct TreeEntry {
    pub address: String,
    pub name: String,
    /// 1-based depth, where the root of the printed subtree is level 1.
    pub level: usize,
    /// "dir" or "page".
    pub kind: &'static str,
    pub url: String,
    pub desc: String,
}

/// One page matched by a metadata search over the documentation tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub title: String,
    pub breadcrumb: String,
    pub url: String,
    pub desc: String,
    pub score: u32,
}

/// A flattened catalog page, used by synchronization and full-text search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocPage {
    pub path: String,
    pub title: String,
    pub breadcrumb: String,
    pub url: String,
    pub desc: String,
}

impl DocTree {
    /// Load the local catalog without syncing, for shell completion.
    pub fn load() -> Result<Option<Self>> {
        Self::load_cached(&crate::doc_index::catalog_path()?)
    }

    /// Read a previously synced catalog, or report that it has yet to be installed.
    pub fn load_cached(local: &Path) -> Result<Option<Self>> {
        let source = match fs::read_to_string(local) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to read catalog {}", local.display()));
            }
        };
        Self::from_json(&source)
            .map(Some)
            .with_context(|| format!("failed to parse documentation catalog {}", local.display()))
    }

    pub fn from_json(source: &str) -> Result<DocTree> {
        let mut tree: DocTree = serde_json::from_str(source)?;
        // Page URLs are stored relative to a shared base; restore the absolute
        // form once, so every consumer sees complete URLs.
        if !tree.url_base.is_empty() {
            let base = tree.url_base.clone();
            for category in &mut tree.categories {
                expand_urls(&mut category.tree, &base);
            }
        }
        validate_page_ids(&tree)?;
        Ok(tree)
    }

    pub fn pages(&self) -> Vec<DocPage> {
        let mut pages = Vec::new();
        for (category_index, category) in self.categories.iter().enumerate() {
            let mut breadcrumb = vec![category.title.as_str()];
            walk_pages(
                &category.tree,
                &(category_index + 1).to_string(),
                &mut breadcrumb,
                &mut |node, path, breadcrumb| {
                    // The walk only visits pages.
                    let Node::Page { name, url, desc } = node else {
                        return;
                    };
                    pages.push(DocPage {
                        path: path.to_owned(),
                        title: name.clone(),
                        breadcrumb: breadcrumb.join(" > "),
                        url: url.clone(),
                        desc: desc.clone(),
                    });
                },
            );
        }
        pages
    }

    /// Resolve the node addressed by a zero-based numeric path.
    ///
    /// The first index selects a category. The category's tree root is what the
    /// bare category number addresses, and every following index descends into
    /// a direct child of the current node.
    pub fn node_at(&self, indices: &[usize]) -> Result<NodeRef<'_>> {
        let (category_index, rest) = indices
            .split_first()
            .ok_or_else(|| anyhow!("documentation path is empty"))?;
        let category = self.categories.get(*category_index).ok_or_else(|| {
            anyhow!(
                "documentation category {} does not exist ({} categories available)",
                category_index + 1,
                self.categories.len()
            )
        })?;
        let mut node = &category.tree;
        let mut address = (category_index + 1).to_string();
        for child_index in rest {
            let children = match node {
                Node::Dir { children, .. } => children,
                Node::Page { .. } => {
                    bail!("documentation path {address} is a page and cannot be descended into")
                }
            };
            let child = children.get(*child_index).ok_or_else(|| {
                anyhow!(
                    "documentation path {address}.{} does not exist (out of range)",
                    child_index + 1
                )
            })?;
            address = format!("{address}.{}", child_index + 1);
            node = child;
        }
        Ok(NodeRef { node, address })
    }

    /// Resolve the page addressed by its globally unique id, e.g.
    /// `arkts-immersive-light-sense-enable`. Matching is case-insensitive; the
    /// returned address is the page's canonical id, ready for `#`-separated
    /// outline addressing.
    pub fn node_by_stem(&self, stem: &str) -> Result<NodeRef<'_>> {
        for category in &self.categories {
            if let Some(node) = find_page_by_id(&category.tree, stem) {
                let address = page_id(node.url()).unwrap_or_else(|| stem.to_owned());
                return Ok(NodeRef { node, address });
            }
        }
        bail!(
            "documentation id `{stem}` does not exist; use `doc search` or `doc ls` to find pages"
        )
    }

    /// Resolve a parsed tree locator against the catalog.
    ///
    /// A single-segment numeric path that addresses no category falls back to
    /// page-id resolution: some ids are pure numbers (e.g. release pages like
    /// `2600`), and `doc ls` prints exactly those ids, so `doc fetch 2600`
    /// must work. Numeric paths that resolve or are multi-segment keep their
    /// (more informative) numeric error when they fail.
    pub fn resolve(&self, locator: &TreeLocator) -> Result<NodeRef<'_>> {
        match locator {
            TreeLocator::Indices(indices) => match self.node_at(indices) {
                Ok(located) => Ok(located),
                Err(numeric_error) => match self.numeric_id_fallback(indices) {
                    // The numeric error is kept on a miss: it is more
                    // informative than the generic page-id error.
                    Some(candidate) => match self.node_by_stem(&candidate) {
                        Ok(located) => Ok(located),
                        Err(_) => Err(numeric_error),
                    },
                    None => Err(numeric_error),
                },
            },
            TreeLocator::Stem(stem) => self.node_by_stem(stem),
        }
    }

    /// The page-id candidate of a single-segment numeric path that addresses no
    /// category. Some ids are pure numbers (release pages like `2600`), and the
    /// catalog prints exactly those ids, so resolution and completion both fall
    /// back to page-id addressing in this case.
    fn numeric_id_fallback(&self, indices: &[usize]) -> Option<String> {
        if indices.len() == 1 && self.node_at(indices).is_err() {
            Some((indices[0] + 1).to_string())
        } else {
            None
        }
    }

    /// Search page metadata without fetching page bodies.
    ///
    /// Every whitespace-separated query term must occur in the page title,
    /// description, breadcrumb, or URL. Exact and title matches rank highest.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let query = normalize_search_text(query);
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.is_empty() || limit == 0 {
            return Vec::new();
        }

        let mut hits = Vec::new();
        for (category_index, category) in self.categories.iter().enumerate() {
            let mut breadcrumb = vec![category.title.as_str()];
            walk_pages(
                &category.tree,
                &(category_index + 1).to_string(),
                &mut breadcrumb,
                &mut |node, path, breadcrumb| {
                    // The walk only visits pages.
                    let Node::Page { name, url, desc } = node else {
                        return;
                    };
                    let query = query.as_str();
                    let title = normalize_search_text(name);
                    let description = normalize_search_text(desc);
                    let breadcrumb_text = breadcrumb.join(" > ");
                    let normalized_breadcrumb = normalize_search_text(&breadcrumb_text);
                    let normalized_url = normalize_search_text(url);
                    let matches_all = terms.iter().all(|term| {
                        title.contains(term)
                            || description.contains(term)
                            || normalized_breadcrumb.contains(term)
                            || normalized_url.contains(term)
                    });
                    if !matches_all {
                        return;
                    }

                    let mut score = 0;
                    if title == query {
                        score += 200;
                    } else if title.contains(query) {
                        score += 100;
                    }
                    if description.contains(query) {
                        score += 40;
                    }
                    if normalized_breadcrumb.contains(query) {
                        score += 30;
                    }
                    for term in &terms {
                        if title.contains(term) {
                            score += 30;
                        }
                        if description.contains(term) {
                            score += 12;
                        }
                        if normalized_breadcrumb.contains(term) {
                            score += 8;
                        }
                        if normalized_url.contains(term) {
                            score += 2;
                        }
                    }
                    hits.push(SearchHit {
                        path: page_id(url).unwrap_or_else(|| path.to_owned()),
                        title: name.clone(),
                        breadcrumb: breadcrumb_text,
                        url: url.clone(),
                        desc: desc.clone(),
                        score,
                    });
                },
            );
        }
        hits.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| left.title.cmp(&right.title))
                .then_with(|| left.path.cmp(&right.path))
        });
        hits.truncate(limit);
        hits
    }
}

fn find_page_by_id<'a>(node: &'a Node, id: &str) -> Option<&'a Node> {
    match node {
        Node::Dir { children, .. } => children.iter().find_map(|child| find_page_by_id(child, id)),
        Node::Page { url, .. }
            if page_id(url).is_some_and(|candidate| candidate.eq_ignore_ascii_case(id)) =>
        {
            Some(node)
        }
        Node::Page { .. } => None,
    }
}

/// Every page id must be unique after case folding: ids are the addressing
/// vocabulary, so a collision would make `fetch <id>` ambiguous.
fn validate_page_ids(tree: &DocTree) -> Result<()> {
    let mut seen: HashMap<String, String> = HashMap::new();
    for page in tree.pages() {
        let Some(id) = page_id(&page.url) else {
            continue;
        };
        let key = id.to_lowercase();
        if let Some(previous) = seen.insert(key, page.url.clone())
            && previous != page.url
        {
            bail!(
                "page id `{id}` is shared by {previous} and {}; page ids must be unique across the catalog",
                page.url
            );
        }
    }
    Ok(())
}

/// Lowercased page id → canonical page URL for every catalog page; the
/// lookup used by [`rewrite_doc_links`] to shorten page links in printed
/// bodies. Storing the URL lets the rewriter confirm a link really targets
/// the catalog page (host included) instead of a same-named foreign page.
pub fn page_urls(tree: &DocTree) -> HashMap<String, String> {
    tree.pages()
        .into_iter()
        .filter_map(|page| page_id(&page.url).map(|id| (id.to_lowercase(), page.url)))
        .collect()
}

/// The `hapx://<id>` reference of a page URL; empty when the URL has no id.
pub fn doc_uri(url: &str) -> String {
    match page_id(url) {
        Some(id) => format!("hapx://{id}"),
        None => String::new(),
    }
}

/// Rewrite the destinations of markdown links that address known catalog pages
/// into `hapx://<id>` form. External links, intra-page anchors, image links,
/// URLs inside fenced or indented code blocks, and inline code are left
/// untouched, so every `hapx://` reference stays resolvable by `doc fetch`.
pub fn rewrite_doc_links(body: &str, pages: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_fence = false;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
        } else if in_fence || line.starts_with("    ") || line.starts_with('\t') {
            // Indented code is detected on the raw line: `trim_start` above
            // would erase the indentation that marks it.
            out.push_str(line);
        } else {
            out.push_str(&rewrite_line_links(line, pages));
        }
    }
    out
}

fn rewrite_line_links(line: &str, pages: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0;
    let mut in_code = false;
    while cursor < line.len() {
        let rest = &line[cursor..];
        if rest.starts_with('`') {
            in_code = !in_code;
            out.push('`');
            cursor += 1;
            continue;
        }
        if in_code {
            let character = rest.chars().next().expect("rest is not empty");
            out.push(character);
            cursor += character.len_utf8();
            continue;
        }
        // The nearest delimiter decides what comes next. A backtick before
        // `](` opens an inline-code span, so the scanner must not jump over it
        // to a destination that is literal text; a link before the next
        // backtick is rewritten as usual. Jumping straight to `](` was what
        // let a span starting mid-line leak its link.
        let link = rest.find("](");
        let tick = rest.find('`');
        if let Some(tick) = tick.filter(|tick| link.is_none_or(|link| *tick < link)) {
            out.push_str(&line[cursor..cursor + tick + 1]);
            in_code = true;
            cursor += tick + 1;
        } else if let Some(relative) = link {
            let link_start = cursor + relative;
            let destination_start = link_start + 2;
            let Some(end_rel) = line[destination_start..].find(')') else {
                out.push_str(&line[cursor..]);
                break;
            };
            let destination_end = destination_start + end_rel;
            let is_image = link_start > 0 && line.as_bytes()[link_start - 1] == b'!';
            let rewritten = (!is_image)
                .then(|| rewrite_destination(&line[destination_start..destination_end], pages))
                .flatten();
            out.push_str(&line[cursor..destination_start]);
            match rewritten {
                Some(replacement) => {
                    out.push_str(&replacement);
                    out.push(')');
                }
                None => out.push_str(&line[destination_start..=destination_end]),
            }
            cursor = destination_end + 1;
        } else {
            out.push_str(&line[cursor..]);
            break;
        }
    }
    out
}

fn rewrite_destination(destination: &str, pages: &HashMap<String, String>) -> Option<String> {
    let destination = destination.trim();
    if destination.starts_with('#') {
        return None;
    }
    // Markdown destinations may carry a title: `url "title"`.
    let url = destination.split_whitespace().next().unwrap_or(destination);
    let id = page_id(url)?;
    let canonical = pages.get(&id.to_lowercase())?;
    // The link must target the catalog page itself, not a foreign page that
    // happens to share its id: both URLs must match once query, fragment, and
    // a trailing `.md`/`.html` extension are stripped (body links usually omit
    // the extension the catalog stores), or be the two verified official routes
    // of that same page.
    if strip_url_tail(url) != strip_url_tail(canonical) && !aliased_same_page(url, canonical) {
        return None;
    }
    Some(format!("hapx://{id}"))
}

fn strip_url_tail(url: &str) -> String {
    let tail = url
        .split(['?', '#'])
        .next()
        .expect("split always yields at least one segment");
    strip_path_extension(tail).to_ascii_lowercase()
}

/// Drop a trailing `.md`/`.html`/`.htm` from the last segment of a path; the
/// single place the extension vocabulary lives.
fn strip_path_extension(path: &str) -> String {
    let (head, last) = match path.rfind('/') {
        Some(cut) => (&path[..=cut], &path[cut + 1..]),
        None => ("", path),
    };
    let lower = last.to_ascii_lowercase();
    for (extension, length) in [(".md", 3), (".html", 5), (".htm", 4)] {
        if lower.ends_with(extension) {
            return format!("{head}{}", &last[..last.len() - length]);
        }
    }
    format!("{head}{last}")
}

/// The origin that serves the official HarmonyOS documentation.
const OFFICIAL_DOC_HOST: &str = "developer.huawei.com";

/// Official path families, under `/consumer/<locale>/doc/`, that address the
/// same pages through different routes.
///
/// The catalog stores each page under the route its Markdown is downloadable
/// from (`.../doccenter-release-notes/<id>.md`), while the bodies link the
/// browser route (`.../harmonyos-releases/<id>`); upstream publishes both
/// families for the same page. This list is
/// the single declaration of that equivalence — a new alias needs upstream
/// evidence and a counter-example test before it may be added here.
const ALIASED_DOC_FAMILIES: &[&str] = &["doccenter-release-notes", "harmonyos-releases"];

/// An official documentation URL decomposed into the parts that decide
/// whether two links address the same catalog page.
struct OfficialDocUrl {
    /// Locale segment right after `/consumer/`, e.g. `cn`.
    locale: String,
    /// Path family right after `/doc/`, e.g. `doccenter-release-notes`.
    family: String,
    /// The path after the family segment, with a trailing extension stripped
    /// from its last segment and case folded. Catalog and browser routes agree
    /// on this part; only the family may differ between them.
    stem: String,
}

/// Parse `https://developer.huawei.com/consumer/<locale>/doc/<family>/<stem>`.
///
/// Structural, not textual: another scheme, a lookalike host
/// (`developer.huawei.com.evil`), an authority carrying userinfo or a port, a
/// path with `.`/`..` segments, or a path of any other shape all yield `None`.
/// A link is therefore only ever recognized as official after being parsed as
/// a URL, never by matching text inside it.
fn official_doc_url(url: &str) -> Option<OfficialDocUrl> {
    if raw_link_has_traversal(url) {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(OFFICIAL_DOC_HOST)
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let rest = parsed.path().strip_prefix("/consumer/")?;
    let (locale, rest) = rest.split_once("/doc/")?;
    let (family, stem) = rest.split_once('/')?;
    if locale.is_empty() || family.is_empty() || stem.is_empty() {
        return None;
    }
    Some(OfficialDocUrl {
        locale: locale.to_ascii_lowercase(),
        family: family.to_ascii_lowercase(),
        stem: strip_path_extension(stem).to_ascii_lowercase(),
    })
}

/// Whether the literal URL text carries a `.` or `..` path segment.
///
/// [`Url`] resolves those segments away before the path can be inspected, so
/// the guard has to read the raw text: a link must not become an alias match
/// merely by *resolving* into an official path. The rule is shared with the
/// catalog build ([`index::raw_path_has_traversal`]), which has to reject the
/// same shapes when it authenticates a collection or a page.
fn raw_link_has_traversal(url: &str) -> bool {
    raw_path_has_traversal(url)
}

/// Whether `link` and the catalog URL `canonical` address the same page through
/// the verified official alias of the path family.
///
/// Both sides must be official documentation URLs ([`official_doc_url`]) in the
/// same locale, both families must be declared in [`ALIASED_DOC_FAMILIES`], and
/// everything after the family must be identical. Nothing else widens the
/// match: another host, another locale, another directory carrying the same id,
/// an unlisted id, or an unparseable URL all keep the original link, and the
/// decision is pure — it performs no request and reads no cache.
fn aliased_same_page(link: &str, canonical: &str) -> bool {
    let (Some(link), Some(canonical)) = (official_doc_url(link), official_doc_url(canonical))
    else {
        return false;
    };
    link.locale == canonical.locale
        && ALIASED_DOC_FAMILIES.contains(&link.family.as_str())
        && ALIASED_DOC_FAMILIES.contains(&canonical.family.as_str())
        && link.stem == canonical.stem
}

/// Depth-first walk over the catalog pages of a subtree, threading the numeric
/// path and deduplicated breadcrumb that [`DocTree::pages`] and
/// [`DocTree::search`] both need; `visit` runs once per page.
fn walk_pages<'a>(
    node: &'a Node,
    path: &str,
    breadcrumb: &mut Vec<&'a str>,
    visit: &mut dyn FnMut(&'a Node, &str, &[&'a str]),
) {
    match node {
        Node::Dir { name, children } => {
            // A directory echoing its parent's name is not pushed again.
            let should_push = breadcrumb.last().is_none_or(|part| *part != name);
            if should_push {
                breadcrumb.push(name);
            }
            for (index, child) in children.iter().enumerate() {
                walk_pages(child, &format!("{path}.{}", index + 1), breadcrumb, visit);
            }
            if should_push {
                breadcrumb.pop();
            }
        }
        Node::Page { .. } => visit(node, path, breadcrumb),
    }
}

fn normalize_search_text(value: &str) -> String {
    value.to_lowercase()
}

/// Prepend `base` to every stored page URL.
fn expand_urls(node: &mut Node, base: &str) {
    match node {
        Node::Dir { children, .. } => {
            for child in children {
                expand_urls(child, base);
            }
        }
        Node::Page { url, .. } => {
            if !url.starts_with("http") {
                *url = format!("{base}{url}");
            }
        }
    }
}

/// Where a documentation path addresses the directory tree: either a numeric
/// 1-based path (e.g. `4.2.1`) or the globally unique page id (e.g.
/// `arkts-immersive-light-sense-enable`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeLocator {
    Indices(Vec<usize>),
    Stem(String),
}

/// A parsed documentation path split into its directory-tree segment and its
/// (optional) page-outline segment.
///
/// `"4.2.1.2"` has a tree locator `Indices([3, 1, 1, 1])` and no outline;
/// `"arkts-x#1.2"` has a `Stem("arkts-x")` locator plus an outline `[0, 1]`.
/// A path carries at most one `#`: everything before it addresses the
/// directory tree, and everything after it addresses a page's outline. An
/// optional `hapx://` prefix is accepted on all forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocPath {
    pub tree: TreeLocator,
    /// Zero-based outline indices past the `#`, when present.
    pub outline: Option<Vec<usize>>,
}

/// Validate a dot-separated numeric segment into zero-based indices, without a
/// `#`. Rejects empty, zero, and non-digit segments.
fn parse_dot(path: &str) -> Result<Vec<usize>> {
    if path.is_empty()
        || !path
            .split('.')
            .all(|segment| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("{path}: not a numeric dot path");
    }
    let mut indices = Vec::new();
    for segment in path.split('.') {
        let index: usize = segment.parse().expect("validated as decimal digits");
        if index == 0 {
            bail!("{path}: indices are 1-based and must be positive");
        }
        indices.push(index - 1);
    }
    Ok(indices)
}

/// Parse a 1-based dot-separated numeric path into zero-based indices
/// (tree-layer only, as used by [`DocTree::node_at`]). `"3.4.2"` becomes
/// `[2, 3, 1]`. This does not accept `#`; use [`parse_doc_path`] for paths that
/// enter a page's outline.
pub fn parse_path(path: &str) -> Result<Vec<usize>> {
    parse_dot(path).map_err(|_| {
        anyhow!("invalid doc path `{path}`: expected numeric doc paths like `4.2.1` or `4.2.1#1.2`")
    })
}

/// Parse a documentation path, splitting the directory-tree segment from an
/// optional `#`-separated page-outline segment.
///
/// The tree segment is either a numeric dot path (`4.2.1`) or a page id
/// (`arkts-x`); an optional `hapx://` prefix is accepted. Both sides must be
/// non-empty dot-separated positive decimals past a `#`. Rejections carry the
/// expected formats.
pub fn parse_doc_path(path: &str) -> Result<DocPath> {
    let path = path.strip_prefix("hapx://").unwrap_or(path);
    if path.matches('#').count() > 1 {
        bail!("{}", invalid_doc_path(path));
    }
    match path.split_once('#') {
        None => Ok(DocPath {
            tree: parse_tree(path)?,
            outline: None,
        }),
        Some((tree_part, outline_part)) => {
            if tree_part.is_empty() || outline_part.is_empty() {
                bail!("{}", invalid_doc_path(path));
            }
            Ok(DocPath {
                tree: parse_tree(tree_part)?,
                outline: Some(parse_path(outline_part)?),
            })
        }
    }
}

/// The standard rejection for an unparseable doc path or tree segment.
fn invalid_doc_path(input: &str) -> String {
    format!(
        "invalid doc path `{input}`: expected numeric doc paths like `4.2.1` or `4.2.1#1.2`, or page ids like `arkts-immersive-light-sense-enable`"
    )
}

/// Parse the tree side of a doc path: numeric dot indices, or a page id.
fn parse_tree(part: &str) -> Result<TreeLocator> {
    match parse_path(part) {
        Ok(indices) => Ok(TreeLocator::Indices(indices)),
        Err(_) if is_plausible_id(part) => Ok(TreeLocator::Stem(part.to_owned())),
        Err(_) => bail!("{}", invalid_doc_path(part)),
    }
}

/// Page ids are flat ASCII tokens (letters, digits, `-`, `_`); anything else
/// (slashes, spaces, `#`) is rejected instead of being treated as an id.
fn is_plausible_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
}

/// Direct children of a node, with each child's address: the page id for
/// pages, the numeric child path for directories. Errors when the node is a
/// page and therefore has no children.
pub fn child_nodes<'a>(node: &'a Node, parent_address: &str) -> Result<Vec<ChildRef<'a>>> {
    match node {
        Node::Dir { children, .. } => Ok(children
            .iter()
            .enumerate()
            .map(|(index, child)| ChildRef {
                node: child,
                address: child_address(child, parent_address, index),
            })
            .collect()),
        Node::Page { .. } => {
            bail!("documentation path {parent_address} is a page and has no children")
        }
    }
}

/// The display address of a child node: its page id when it is a page, its
/// numeric child path when it is a directory.
fn child_address(node: &Node, parent_address: &str, index: usize) -> String {
    match node {
        Node::Page { url, .. } => {
            page_id(url).unwrap_or_else(|| format!("{parent_address}.{}", index + 1))
        }
        Node::Dir { .. } => format!("{parent_address}.{}", index + 1),
    }
}

/// Depth-limited tree traversal starting at `node`, which is printed at
/// `start_address` as level 1. Children of a node at level `N` are included
/// only while `N < max_depth`; a `max_depth` of zero means unlimited depth.
pub fn subtree_entries(node: &Node, start_address: &str, max_depth: usize) -> Vec<TreeEntry> {
    let mut entries = Vec::new();
    collect_entries(node, start_address, 1, max_depth, &mut entries);
    entries
}

/// Resolve a documentation reference and traverse its directory or outline
/// subtree. Page references include the page as level 1 and its top-level
/// outline sections below it; section references use the selected section as
/// level 1. Resolving a page outline fetches its body through `fetch_body`.
pub fn resolved_subtree_entries(
    tree: &DocTree,
    path: &DocPath,
    max_depth: usize,
    fetch_body: BodyFetcher<'_>,
) -> Result<Vec<TreeEntry>> {
    let located = tree.resolve(&path.tree)?;
    if !located.node.is_page() {
        if path.outline.is_some() {
            bail!(
                "documentation path {} is a directory and has no outline; use `doc ls` to browse it",
                located.address
            );
        }
        return Ok(subtree_entries(located.node, &located.address, max_depth));
    }

    let url = located.node.url();
    let page_address = page_id(url).unwrap_or_else(|| located.address.clone());
    let page_entry = || TreeEntry {
        address: page_address.clone(),
        name: located.node.name().to_owned(),
        level: 1,
        kind: "page",
        url: url.to_owned(),
        desc: located.node.desc().to_owned(),
    };
    if path.outline.is_none() && max_depth == 1 {
        return Ok(vec![page_entry()]);
    }

    let body = fetch_body(url)?;
    let outline = crate::outline::parse_outline(&body);
    match (&path.outline, outline) {
        (None, None) => Ok(vec![page_entry()]),
        (Some(_), None) => {
            bail!("documentation path {page_address} is a page without a heading outline")
        }
        (None, Some(root)) => {
            let mut entries = vec![page_entry()];
            if max_depth == 0 || max_depth > 1 {
                for (index, child) in root.children.iter().enumerate() {
                    collect_outline_entries(
                        child,
                        &format!("{page_address}#{}", index + 1),
                        2,
                        max_depth,
                        &mut entries,
                    );
                }
            }
            Ok(entries)
        }
        (Some(indices), Some(root)) => {
            let (node, address) = outline_node_at(&root, &page_address, indices)?;
            let mut entries = Vec::new();
            collect_outline_entries(node, &address, 1, max_depth, &mut entries);
            Ok(entries)
        }
    }
}

fn collect_outline_entries(
    node: &crate::outline::OutlineNode,
    address: &str,
    level: usize,
    max_depth: usize,
    out: &mut Vec<TreeEntry>,
) {
    out.push(TreeEntry {
        address: address.to_owned(),
        name: node.title.clone(),
        level,
        kind: if node.has_children() { "dir" } else { "page" },
        url: String::new(),
        desc: String::new(),
    });
    if max_depth == 0 || level < max_depth {
        for (index, child) in node.children.iter().enumerate() {
            collect_outline_entries(
                child,
                &format!("{address}.{}", index + 1),
                level + 1,
                max_depth,
                out,
            );
        }
    }
}

fn outline_node_at<'a>(
    root: &'a crate::outline::OutlineNode,
    page_address: &str,
    indices: &[usize],
) -> Result<(&'a crate::outline::OutlineNode, String)> {
    let mut current = root;
    let mut current_address = page_address.to_owned();
    for (step, index) in indices.iter().enumerate() {
        let child_address = if step == 0 {
            format!("{page_address}#{}", index + 1)
        } else {
            format!("{current_address}.{}", index + 1)
        };
        current = current.children.get(*index).ok_or_else(|| {
            anyhow!("documentation path {child_address} does not exist (out of range)")
        })?;
        current_address = child_address;
    }
    Ok((current, current_address))
}

fn collect_entries(
    node: &Node,
    address: &str,
    level: usize,
    max_depth: usize,
    out: &mut Vec<TreeEntry>,
) {
    out.push(TreeEntry {
        address: match node {
            Node::Page { url, .. } => page_id(url).unwrap_or_else(|| address.to_owned()),
            Node::Dir { .. } => address.to_owned(),
        },
        name: node.name().to_owned(),
        level,
        kind: if node.is_page() { "page" } else { "dir" },
        url: node.url().to_owned(),
        desc: node.desc().to_owned(),
    });
    if (max_depth == 0 || level < max_depth)
        && let Node::Dir { children, .. } = node
    {
        for (index, child) in children.iter().enumerate() {
            let child_address = child_address(child, address, index);
            collect_entries(child, &child_address, level + 1, max_depth, out);
        }
    }
}

pub fn complete_paths(tree: &DocTree, prefix: &str) -> Vec<String> {
    let prefix = prefix.trim_start_matches("hapx://").trim_end_matches('.');
    if prefix.is_empty() {
        return (1..=tree.categories.len())
            .map(|index| index.to_string())
            .collect();
    }
    let Ok(indices) = parse_path(prefix) else {
        // Not a numeric path: treat the prefix as a page id.
        return id_prefix_completions(tree, prefix);
    };
    // Out-of-range single-segment numbers may be numeric page ids (release
    // pages like `2600`): complete them like any other id prefix.
    if let Some(candidate) = tree.numeric_id_fallback(&indices) {
        return id_prefix_completions(tree, &candidate);
    }
    let Ok(located) = tree.node_at(&indices) else {
        return Vec::new();
    };
    match located.node {
        Node::Dir { .. } => child_nodes(located.node, &located.address)
            .map(|children| children.into_iter().map(|child| child.address).collect())
            .unwrap_or_default(),
        Node::Page { .. } => Vec::new(),
    }
}

/// Every catalog page id starting with `query` (case-insensitive), sorted and
/// deduplicated.
fn id_prefix_completions(tree: &DocTree, query: &str) -> Vec<String> {
    let query = query.to_lowercase();
    let mut completions = tree
        .pages()
        .into_iter()
        .filter_map(|page| page_id(&page.url).filter(|id| id.to_lowercase().starts_with(&query)))
        .collect::<Vec<_>>();
    completions.sort();
    completions.dedup();
    completions
}

/// Resolve a page body, reading the stored local copy first and downloading on
/// a miss. Local copies never expire automatically; pass `refresh` to download
/// the page again (and reindex it) even when a copy already exists.
pub fn fetch_page(
    url: &str,
    verbose: bool,
    refresh: bool,
    download: &dyn Fn(&str, bool) -> Result<String>,
) -> Result<String> {
    let store = crate::doc_index::DocumentStore::discover()?;
    if !refresh && let Some(body) = store.read_page(url)? {
        return Ok(body);
    }
    let body = download(url, verbose).with_context(|| format!("failed to fetch {url}"))?;
    store.store_and_index(url, &body)?;
    Ok(body)
}

/// A body resolver: maps a page URL to its markdown body, storing it in the
/// document store (or, in tests, an injected mapping).
pub type BodyFetcher<'a> = &'a mut dyn FnMut(&str) -> Result<String>;

/// The kind of a resolved documentation location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// A directory node in the documentation catalog.
    Dir,
    /// A leaf page node in the documentation catalog.
    Page,
    /// A heading section inside a page's outline.
    Outline,
}

/// One next-level child of a resolved node, for `doc ls`.
#[derive(Debug, Clone)]
pub struct DocChild {
    pub address: String,
    pub name: String,
    pub url: String,
    pub desc: String,
    /// Whether this child can be drilled into further (a dir, or an outline
    /// section with sub-headings).
    pub can_descend: bool,
}

/// A resolved documentation location, unifying tree and outline nodes.
#[derive(Debug, Clone)]
pub struct DocNode {
    pub kind: DocKind,
    pub address: String,
    pub name: String,
    pub url: String,
    pub desc: String,
    pub children: Vec<DocChild>,
    /// For an outline node, the raw markdown slice to print via `doc fetch`.
    pub slice: Option<String>,
}

/// Direct children of an outline node, addressed relative to `prefix`.
///
/// Children of the page root (whose `prefix` has no `#`) use a single `#`
/// separator (`4.2.1.2#1`, `4.2.1.2#2`); deeper outline levels (whose `prefix`
/// already contains `#`) continue with a dot (`4.2.1.2#1.2`).
fn outline_children(node: &crate::outline::OutlineNode, prefix: &str) -> Vec<DocChild> {
    let separator = if prefix.contains('#') { "." } else { "#" };
    node.children
        .iter()
        .enumerate()
        .map(|(index, child)| DocChild {
            address: format!("{prefix}{separator}{}", index + 1),
            name: child.title.clone(),
            url: String::new(),
            desc: String::new(),
            can_descend: child.has_children(),
        })
        .collect()
}

fn dir_node(node: &Node, address: &str) -> Result<DocNode> {
    let children = child_nodes(node, address)?
        .into_iter()
        .map(|child| DocChild {
            address: child.address,
            name: child.node.name().to_owned(),
            url: child.node.url().to_owned(),
            desc: child.node.desc().to_owned(),
            can_descend: matches!(child.node, Node::Dir { .. }),
        })
        .collect();
    Ok(DocNode {
        kind: DocKind::Dir,
        address: address.to_owned(),
        name: node.name().to_owned(),
        url: String::new(),
        desc: String::new(),
        children,
        slice: None,
    })
}

/// Resolve a documentation path against the tree, extending into a page's
/// outline when the path carries a `#`-separated outline segment.
///
/// The `tree` segment is resolved in the documentation catalog exactly as
/// [`DocTree::node_at`] does. With no `#` segment, a path that lands exactly on
/// a leaf page returns [`DocKind::Page`] without fetching. With a `#` segment,
/// the page body is fetched (through `fetch_body`) and the outline indices
/// descend through the parsed outline, returning [`DocKind::Outline`].
pub fn resolve_node(
    tree: &DocTree,
    path: &DocPath,
    fetch_body: BodyFetcher<'_>,
) -> Result<DocNode> {
    let located = tree.resolve(&path.tree)?;
    let node = located.node;
    // Pages carry their id as address (outline sections then read
    // `id#1.2`); directories keep their numeric path.
    let address = match node {
        Node::Page { url, .. } => page_id(url).unwrap_or_else(|| located.address.clone()),
        Node::Dir { .. } => located.address,
    };
    match &path.outline {
        None => Ok(match node {
            Node::Dir { .. } => dir_node(node, &address)?,
            Node::Page { .. } => DocNode {
                kind: DocKind::Page,
                address,
                name: node.name().to_owned(),
                url: node.url().to_owned(),
                desc: node.desc().to_owned(),
                children: Vec::new(),
                slice: None,
            },
        }),
        Some(outline_indices) => {
            if !node.is_page() {
                bail!(
                    "documentation path {address} is a directory and has no outline; use `doc ls` to browse it"
                );
            }
            let url = node.url();
            let body = fetch_body(url)?;
            let outline = crate::outline::parse_outline(&body).ok_or_else(|| {
                anyhow!("documentation path {address} is a page without a heading outline")
            })?;
            let (current, current_address) = outline_node_at(&outline, &address, outline_indices)?;
            Ok(DocNode {
                kind: DocKind::Outline,
                address: current_address.clone(),
                name: current.title.clone(),
                url: String::new(),
                desc: String::new(),
                children: outline_children(current, &current_address),
                slice: Some(current.slice.clone()),
            })
        }
    }
}

/// Fetch a page and return its parsed outline root alongside the raw body.
///
/// The outline root is `None` when the body has no headings; the raw body is
/// still returned so callers can fall back to printing it instead of only
/// pointing at `doc fetch`. Errors only when fetching the body fails.
pub fn page_outline(
    url: &str,
    fetch_body: BodyFetcher<'_>,
) -> Result<(Option<crate::outline::OutlineNode>, String)> {
    let body = fetch_body(url)?;
    Ok((crate::outline::parse_outline(&body), body))
}

/// Outline-aware path completion.
///
/// Tree-only candidates (root ids and directory children) are delegated to
/// [`complete_paths`]. Once the prefix carries a `#` (entering a page's
/// outline), completion switches to the outline tree: [`complete_outline_path`]
/// fetches the page and offers the addressed section's children. Tree-layer
/// completion never mixes in `#` forms; only prefixes that include `#` produce
/// them.
pub fn complete_paths_fetch(
    tree: &DocTree,
    prefix: &str,
    fetch_body: BodyFetcher<'_>,
) -> Vec<String> {
    match prefix.split_once('#') {
        Some((tree_part, outline_part)) => {
            complete_outline_path(tree, tree_part, outline_part, fetch_body)
        }
        None => complete_paths(tree, prefix),
    }
}

/// Complete an outline path whose prefix already contains `#`. `tree_part` is
/// resolved to a page; the page body is fetched and the addressed outline
/// section's children (or the page's top-level sections when `outline_part` is
/// empty) are returned as `#`-separated candidate ids.
fn complete_outline_path(
    tree: &DocTree,
    tree_part: &str,
    outline_part: &str,
    fetch_body: BodyFetcher<'_>,
) -> Vec<String> {
    let tree_part = tree_part.trim_start_matches("hapx://");
    let locator = match parse_path(tree_part) {
        Ok(indices) => TreeLocator::Indices(indices),
        Err(_) => TreeLocator::Stem(tree_part.trim_end_matches('.').to_owned()),
    };
    let Ok(located) = tree.resolve(&locator) else {
        return Vec::new();
    };
    let Node::Page { url, .. } = located.node else {
        return Vec::new();
    };
    // Outline addresses root at the page's id, even when the page was
    // addressed numerically.
    let address = page_id(url).unwrap_or_else(|| located.address.clone());
    let Ok((Some(root), _)) = page_outline(url, fetch_body) else {
        return Vec::new();
    };
    let trimmed = outline_part.trim_end_matches('.');
    if trimmed.is_empty() {
        // Top-level outline sections under the page.
        return outline_children(&root, &address)
            .into_iter()
            .map(|child| child.address)
            .collect();
    }
    let Ok(indices) = parse_path(trimmed) else {
        return Vec::new();
    };
    let mut current = root;
    let mut current_address = address.clone();
    for (step, index) in indices.iter().enumerate() {
        let child_address = if step == 0 {
            format!("{address}#{}", index + 1)
        } else {
            format!("{current_address}.{}", index + 1)
        };
        let Some(child) = current.children.get(*index).cloned() else {
            return Vec::new();
        };
        current = child;
        current_address = child_address;
    }
    outline_children(&current, &current_address)
        .into_iter()
        .map(|child| child.address)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tree() -> DocTree {
        DocTree {
            url_base: String::new(),
            categories: vec![
                Category {
                    slug: "docs-start".to_owned(),
                    title: "Start".to_owned(),
                    tree: Node::Dir {
                        name: "指南".to_owned(),
                        children: vec![
                            Node::Page {
                                name: "安装".to_owned(),
                                url: "/install".to_owned(),
                                desc: "安装说明".to_owned(),
                            },
                            Node::Dir {
                                name: "构建".to_owned(),
                                children: vec![Node::Page {
                                    name: "签名".to_owned(),
                                    url: "/sign".to_owned(),
                                    desc: "签名说明".to_owned(),
                                }],
                            },
                        ],
                    },
                },
                Category {
                    slug: "docs-api".to_owned(),
                    title: "API".to_owned(),
                    tree: Node::Page {
                        name: "API 总览".to_owned(),
                        url: "/api".to_owned(),
                        desc: "API 文档".to_owned(),
                    },
                },
            ],
        }
    }

    #[test]
    fn parse_path_handles_valid_and_invalid_paths() {
        assert_eq!(parse_path("3.4.2").unwrap(), vec![2, 3, 1]);
        assert_eq!(parse_path("1").unwrap(), vec![0]);
        assert_eq!(parse_path("12.34").unwrap(), vec![11, 33]);

        assert!(parse_path("").is_err());
        assert!(parse_path("0").is_err());
        assert!(parse_path("3.0.1").is_err());
        assert!(parse_path("3.a.2").is_err());
        assert!(parse_path("3..1").is_err());
        assert!(parse_path(".").is_err());
        // The finalized contract: only dot-separated decimal numbers are
        // accepted, and rejections explain the required format.
        for bad in ["4/2/1", "4.2.", "abc", "", "1,2", "4 2"] {
            let error = parse_path(bad).unwrap_err().to_string();
            assert!(
                error.contains("expected numeric doc paths") && error.contains("`4.2.1`"),
                "unexpected error for {bad:?}: {error}"
            );
        }
    }

    #[test]
    fn parse_doc_path_splits_tree_and_outline_segments() {
        // Tree-only paths carry no outline segment.
        assert_eq!(
            parse_doc_path("4").unwrap(),
            DocPath {
                tree: TreeLocator::Indices(vec![3]),
                outline: None
            }
        );
        assert_eq!(
            parse_doc_path("4.2").unwrap(),
            DocPath {
                tree: TreeLocator::Indices(vec![3, 1]),
                outline: None
            }
        );
        // A `#` splits off the outline segment.
        assert_eq!(
            parse_doc_path("4.2.1#1").unwrap(),
            DocPath {
                tree: TreeLocator::Indices(vec![3, 1, 0]),
                outline: Some(vec![0])
            }
        );
        assert_eq!(
            parse_doc_path("4.2.1#1.2").unwrap(),
            DocPath {
                tree: TreeLocator::Indices(vec![3, 1, 0]),
                outline: Some(vec![0, 1])
            }
        );

        // At most one `#`, non-empty sides, and positive indices on both sides.
        for bad in ["4/2", "4.2#", "#1", "4#1#2", "4.2.1#0", ""] {
            let error = parse_doc_path(bad).unwrap_err().to_string();
            assert!(
                error.contains("expected numeric doc paths") && error.contains("`4.2.1#1.2`"),
                "unexpected error for {bad:?}: {error}"
            );
        }
    }

    #[test]
    fn expand_urls_restores_absolute_page_urls() {
        let mut tree = Node::Dir {
            name: "r".to_owned(),
            children: vec![
                Node::Page {
                    name: "a".to_owned(),
                    url: "guides/a.md".to_owned(),
                    desc: String::new(),
                },
                Node::Page {
                    name: "b".to_owned(),
                    url: "https://elsewhere.test/b.md".to_owned(),
                    desc: String::new(),
                },
            ],
        };
        expand_urls(&mut tree, "https://example.com/doc/");
        let Node::Dir { children, .. } = &tree else {
            panic!("root must be a dir");
        };
        assert_eq!(children[0].url(), "https://example.com/doc/guides/a.md");
        // Stored absolute URLs are left untouched.
        assert_eq!(children[1].url(), "https://elsewhere.test/b.md");
    }

    #[test]
    fn child_nodes_mixes_dir_and_page_and_keeps_duplicate_names() {
        let mut tree = sample_tree();
        // A directory and a page sharing a name must both appear, in order.
        tree.categories[0].tree = Node::Dir {
            name: "构建".to_owned(),
            children: vec![
                Node::Dir {
                    name: "开发基础知识".to_owned(),
                    children: vec![Node::Page {
                        name: "签名".to_owned(),
                        url: "/sign".to_owned(),
                        desc: "签名说明".to_owned(),
                    }],
                },
                Node::Page {
                    name: "开发基础知识".to_owned(),
                    url: "/intro".to_owned(),
                    desc: "开发基础知识".to_owned(),
                },
            ],
        };
        let root = tree.node_at(&[0]).unwrap();
        let children = child_nodes(root.node, &root.address).unwrap();
        let kinds = children
            .iter()
            .map(|c| if c.node.is_page() { "page" } else { "dir" })
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["dir", "page"]);
        assert_eq!(children[0].address, "1.1");
        assert_eq!(children[1].address, "intro");
        assert_eq!(children[0].node.name(), "开发基础知识");
        assert_eq!(children[1].node.name(), "开发基础知识");
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn node_at_resolves_directories_pages_and_out_of_range_paths() {
        let tree = sample_tree();

        let root = tree.node_at(&[0]).unwrap();
        assert_eq!(root.address, "1");
        assert_eq!(root.node.name(), "指南");
        assert!(!root.node.is_page());

        let page = tree.node_at(&[0, 0]).unwrap();
        assert_eq!(page.address, "1.1");
        assert_eq!(page.node.name(), "安装");
        assert!(page.node.is_page());

        let dir = tree.node_at(&[0, 1]).unwrap();
        assert_eq!(dir.address, "1.2");
        assert_eq!(dir.node.name(), "构建");
        assert!(!dir.node.is_page());

        let leaf = tree.node_at(&[0, 1, 0]).unwrap();
        assert_eq!(leaf.address, "1.2.1");
        assert_eq!(leaf.node.url(), "/sign");

        // A category whose tree root is itself a page.
        let lone_page = tree.node_at(&[1]).unwrap();
        assert_eq!(lone_page.address, "2");
        assert!(lone_page.node.is_page());

        assert!(tree.node_at(&[0, 2]).is_err());
        assert!(tree.node_at(&[2]).is_err());
        // Descending into an intermediate page is an error.
        assert!(tree.node_at(&[1, 0]).is_err());
        // An empty path addresses nothing.
        assert!(tree.node_at(&[]).is_err());
    }

    #[test]
    fn child_nodes_lists_direct_children_with_addresses() {
        let tree = sample_tree();

        let root = tree.node_at(&[0]).unwrap();
        let children = child_nodes(root.node, &root.address).unwrap();
        let names = children
            .iter()
            .map(|child| child.node.name().to_owned())
            .collect::<Vec<_>>();
        let addresses = children
            .iter()
            .map(|child| child.address.clone())
            .collect::<Vec<_>>();
        assert_eq!(names, ["安装", "构建"]);
        // Pages carry their id; directories keep their numeric path.
        assert_eq!(addresses, ["install", "1.2"]);

        // Pages have no children to list.
        let page = tree.node_at(&[0, 0]).unwrap();
        assert!(child_nodes(page.node, &page.address).is_err());
    }

    #[test]
    fn subtree_entries_respect_depth_limit() {
        let tree = sample_tree();
        let root = tree.node_at(&[0]).unwrap();

        let depth_one = subtree_entries(root.node, &root.address, 1);
        assert_eq!(
            depth_one
                .iter()
                .map(|entry| entry.address.clone())
                .collect::<Vec<_>>(),
            ["1"]
        );

        let depth_two = subtree_entries(root.node, &root.address, 2);
        assert_eq!(
            depth_two
                .iter()
                .map(|entry| entry.address.clone())
                .collect::<Vec<_>>(),
            ["1", "install", "1.2"]
        );
        assert_eq!(
            depth_two
                .iter()
                .map(|entry| entry.level)
                .collect::<Vec<_>>(),
            [1, 2, 2]
        );

        let depth_three = subtree_entries(root.node, &root.address, 3);
        assert_eq!(
            depth_three
                .iter()
                .map(|entry| entry.address.clone())
                .collect::<Vec<_>>(),
            ["1", "install", "1.2", "sign"]
        );

        let unlimited = subtree_entries(root.node, &root.address, 0);
        assert_eq!(
            unlimited
                .iter()
                .map(|entry| entry.address.clone())
                .collect::<Vec<_>>(),
            ["1", "install", "1.2", "sign"]
        );

        // A page prints only itself regardless of the depth budget.
        let page = tree.node_at(&[1]).unwrap();
        let page_entries = subtree_entries(page.node, &page.address, 8);
        assert_eq!(page_entries.len(), 1);
        assert_eq!(page_entries[0].address, "api");
        assert_eq!(page_entries[0].name, "API 总览");
        assert_eq!(page_entries[0].kind, "page");
    }

    #[test]
    fn resolved_subtree_entries_traverse_page_and_section_outlines() {
        let tree = sample_tree();
        let body = "# 安装\n\n## 准备\n\n### 环境\n\n## 步骤\n";
        let mut resolver = |url: &str| {
            assert_eq!(url, "/install");
            Ok(body.to_owned())
        };

        let page = parse_doc_path("hapx://install").unwrap();
        let depth_two = resolved_subtree_entries(&tree, &page, 2, &mut resolver).unwrap();
        assert_eq!(
            depth_two
                .iter()
                .map(|entry| (entry.address.as_str(), entry.level))
                .collect::<Vec<_>>(),
            [("install", 1), ("install#1", 2), ("install#2", 2)]
        );

        let unlimited = resolved_subtree_entries(&tree, &page, 0, &mut resolver).unwrap();
        assert_eq!(
            unlimited
                .iter()
                .map(|entry| entry.address.as_str())
                .collect::<Vec<_>>(),
            ["install", "install#1", "install#1.1", "install#2"]
        );

        let section = parse_doc_path("hapx://install#1").unwrap();
        let section_entries = resolved_subtree_entries(&tree, &section, 0, &mut resolver).unwrap();
        assert_eq!(
            section_entries
                .iter()
                .map(|entry| (entry.address.as_str(), entry.level))
                .collect::<Vec<_>>(),
            [("install#1", 1), ("install#1.1", 2)]
        );
    }

    #[test]
    fn resolved_subtree_entries_cover_page_outline_boundaries() {
        let tree = sample_tree();
        let page = parse_doc_path("install").unwrap();
        let mut no_fetch =
            |_: &str| -> Result<String> { panic!("depth one should not fetch a page body") };
        let depth_one = resolved_subtree_entries(&tree, &page, 1, &mut no_fetch).unwrap();
        assert_eq!(depth_one.len(), 1);
        assert_eq!(depth_one[0].address, "install");

        let mut headingless = |_: &str| Ok("plain body without headings\n".to_owned());
        let entries = resolved_subtree_entries(&tree, &page, 0, &mut headingless).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].address, "install");

        let missing = parse_doc_path("install#3").unwrap();
        let mut resolver = |_: &str| Ok("# 安装\n\n## 唯一章节\n".to_owned());
        let error = match resolved_subtree_entries(&tree, &missing, 0, &mut resolver) {
            Ok(_) => panic!("out-of-range section should fail"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("install#3") && error.contains("out of range"));

        let directory_section = parse_doc_path("1#1").unwrap();
        let mut no_fetch = |_: &str| -> Result<String> {
            panic!("directory section validation should not fetch a page body")
        };
        let error = match resolved_subtree_entries(&tree, &directory_section, 0, &mut no_fetch) {
            Ok(_) => panic!("a directory cannot have an outline section"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("directory") && error.contains("no outline"));
    }

    #[test]
    fn document_store_uses_hashed_paths_and_round_trips() {
        let url = "https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/application-dev-guide.md";
        let dir = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(dir.path().to_path_buf());
        assert!(store.read_page(url).unwrap().is_none());
        store.store_page(url, "# body\nline two\n").unwrap();
        assert_eq!(
            store.read_page(url).unwrap().as_deref(),
            Some("# body\nline two\n")
        );
        assert!(store.page_path(url).is_file());
    }

    #[test]
    fn complete_paths_maps_prefixes_to_next_level_ids() {
        let tree = sample_tree();

        // Empty prefix lists root (category) ids.
        assert_eq!(complete_paths(&tree, ""), ["1", "2"]);
        // A trailing dot descends into the addressed node; pages complete to
        // their id, directories to their numeric child path.
        assert_eq!(complete_paths(&tree, "1."), ["install", "1.2"]);
        assert_eq!(complete_paths(&tree, "1.2."), ["sign"]);
        // A bare prefix yields the direct children of the addressed node.
        assert_eq!(complete_paths(&tree, "1.2"), ["sign"]);
        // A page leaf yields no candidates.
        assert!(complete_paths(&tree, "1.1").is_empty());
        assert!(complete_paths(&tree, "2").is_empty());
        // A non-numeric prefix is a (partial) page id and completes globally;
        // an exact id is offered back so completion can confirm it.
        assert_eq!(complete_paths(&tree, "ins"), ["install"]);
        assert_eq!(complete_paths(&tree, "install"), ["install"]);
        assert_eq!(complete_paths(&tree, "hapx://install"), ["install"]);
        // Malformed prefixes yield nothing rather than panicking.
        assert!(complete_paths(&tree, "1/2").is_empty());
        assert!(complete_paths(&tree, "9").is_empty());
    }

    const INSTALL_BODY: &str =
        "# 安装指南\nintro\n\n## 系统要求\n要求正文\n\n## 快速开始\n### 准备\n准备正文\n";

    fn body_resolver() -> impl FnMut(&str) -> Result<String> {
        |url: &str| match url {
            "/install" => Ok(INSTALL_BODY.to_owned()),
            "/sign" => Ok("# 签名\n".to_owned()),
            "/api" => Ok("纯文本页，没有标题。\n".to_owned()),
            other => Err(anyhow!("unexpected url {other}")),
        }
    }

    #[test]
    fn resolve_node_drills_from_file_page_into_outline_sections() {
        let tree = sample_tree();
        let mut resolver = body_resolver();

        // The page itself resolves without fetching.
        let page = resolve_node(
            &tree,
            &DocPath {
                tree: TreeLocator::Indices(vec![0, 0]),
                outline: None,
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(page.kind, DocKind::Page);
        assert_eq!(page.address, "install");
        assert_eq!(page.url, "/install");
        assert!(page.slice.is_none());

        // Descending one outline level reaches the first section.
        let section = resolve_node(
            &tree,
            &DocPath {
                tree: TreeLocator::Indices(vec![0, 0]),
                outline: Some(vec![0]),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(section.kind, DocKind::Outline);
        assert_eq!(section.address, "install#1");
        assert_eq!(section.name, "系统要求");
        assert_eq!(section.slice.as_deref(), Some("## 系统要求\n要求正文"));
        assert!(section.children.is_empty());

        // The second section carries its sub-heading as a child.
        let quick = resolve_node(
            &tree,
            &DocPath {
                tree: TreeLocator::Indices(vec![0, 0]),
                outline: Some(vec![1]),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(quick.address, "install#2");
        assert_eq!(quick.name, "快速开始");
        assert!(quick.children.iter().any(|c| c.address == "install#2.1"));
        assert!(quick.slice.as_deref().unwrap().contains("### 准备"));

        // Drilling into the sub-heading returns its own slice.
        let prep = resolve_node(
            &tree,
            &DocPath {
                tree: TreeLocator::Indices(vec![0, 0]),
                outline: Some(vec![1, 0]),
            },
            &mut resolver,
        )
        .unwrap();
        assert_eq!(prep.address, "install#2.1");
        assert_eq!(prep.name, "准备");
        assert_eq!(prep.slice.as_deref(), Some("### 准备\n准备正文"));

        // Out-of-range sections error out.
        assert!(
            resolve_node(
                &tree,
                &DocPath {
                    tree: TreeLocator::Indices(vec![0, 0]),
                    outline: Some(vec![0, 0]),
                },
                &mut resolver,
            )
            .is_err()
        );
        assert!(
            resolve_node(
                &tree,
                &DocPath {
                    tree: TreeLocator::Indices(vec![0, 0]),
                    outline: Some(vec![9]),
                },
                &mut resolver,
            )
            .is_err()
        );
        // A `#` cannot descend into a directory.
        assert!(
            resolve_node(
                &tree,
                &DocPath {
                    tree: TreeLocator::Indices(vec![0, 1]),
                    outline: Some(vec![0]),
                },
                &mut resolver,
            )
            .is_err()
        );
    }

    #[test]
    fn page_outline_is_none_for_heading_less_pages() {
        let mut resolver = body_resolver();
        // Category 2's tree root is a page whose body has no headings.
        let (outline, body) = page_outline("/api", &mut resolver).unwrap();
        assert!(outline.is_none());
        // The raw body travels with the outline so callers can print it.
        assert_eq!(body, "纯文本页，没有标题。\n");
        // A heading-ful page yields a root outline.
        let (outline, body) = page_outline("/install", &mut resolver).unwrap();
        assert_eq!(outline.unwrap().title, "安装指南");
        assert_eq!(body, INSTALL_BODY);
    }

    #[test]
    fn complete_paths_fetch_offers_outline_candidates_past_a_page() {
        let tree = sample_tree();
        let mut resolver = body_resolver();

        // Root ids and tree dir children still complete without fetching.
        assert_eq!(complete_paths_fetch(&tree, "", &mut resolver), ["1", "2"]);
        assert_eq!(complete_paths_fetch(&tree, "1.2.", &mut resolver), ["sign"]);
        // A bare page id (with or without a trailing dot but no `#`) offers no
        // outline candidates; entering the outline needs an explicit `#`.
        assert!(complete_paths_fetch(&tree, "1.1", &mut resolver).is_empty());
        assert!(complete_paths_fetch(&tree, "1.1.", &mut resolver).is_empty());
        // `#` enters the outline: the page's top-level sections are offered,
        // rooted at the page id (numeric addressing included).
        assert_eq!(
            complete_paths_fetch(&tree, "1.1#", &mut resolver),
            ["install#1", "install#2"]
        );
        assert_eq!(
            complete_paths_fetch(&tree, "install#", &mut resolver),
            ["install#1", "install#2"]
        );
        assert_eq!(
            complete_paths_fetch(&tree, "hapx://install#", &mut resolver),
            ["install#1", "install#2"]
        );
        // A section with no sub-headings completes to nothing.
        assert!(complete_paths_fetch(&tree, "1.1#1", &mut resolver).is_empty());
        assert!(complete_paths_fetch(&tree, "1.1#1.", &mut resolver).is_empty());
        // A section with sub-headings offers them (trailing dot or not).
        assert_eq!(
            complete_paths_fetch(&tree, "1.1#2", &mut resolver),
            ["install#2.1"]
        );
        assert_eq!(
            complete_paths_fetch(&tree, "1.1#2.", &mut resolver),
            ["install#2.1"]
        );
        // Reaching a leaf section offers nothing further.
        assert!(complete_paths_fetch(&tree, "1.1#2.1", &mut resolver).is_empty());
        // Malformed prefixes (tree or outline side) yield nothing.
        assert!(complete_paths_fetch(&tree, "1/2", &mut resolver).is_empty());
        assert!(complete_paths_fetch(&tree, "1.1#x", &mut resolver).is_empty());
        assert!(complete_paths_fetch(&tree, "9", &mut resolver).is_empty());
    }

    #[test]
    fn search_matches_metadata_without_page_bodies() {
        let tree = sample_tree();

        let hits = tree.search("签名", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "sign");
        assert_eq!(hits[0].title, "签名");
        assert_eq!(hits[0].breadcrumb, "Start > 指南 > 构建");

        let hits = tree.search("start 签名说明", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "sign");

        assert!(tree.search("正文独有词", 10).is_empty());
        assert!(tree.search("", 10).is_empty());
        assert!(tree.search("安装", 0).is_empty());
    }

    #[test]
    fn search_ranks_title_matches_and_honors_limit() {
        let tree = sample_tree();
        let hits = tree.search("API", 1);

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "API 总览");
        assert!(hits[0].score > 0);
    }

    #[test]
    fn parse_doc_path_accepts_page_ids_and_hapx_schemes() {
        assert_eq!(
            parse_doc_path("arkts-immersive-light-sense-enable").unwrap(),
            DocPath {
                tree: TreeLocator::Stem("arkts-immersive-light-sense-enable".to_owned()),
                outline: None,
            }
        );
        // `#` sections and the `hapx://` prefix combine freely.
        assert_eq!(
            parse_doc_path("hapx://arkts-x#1.2").unwrap(),
            DocPath {
                tree: TreeLocator::Stem("arkts-x".to_owned()),
                outline: Some(vec![0, 1]),
            }
        );
        // Numeric paths still parse to indices.
        assert_eq!(
            parse_doc_path("4.2.1#1").unwrap(),
            DocPath {
                tree: TreeLocator::Indices(vec![3, 1, 0]),
                outline: Some(vec![0]),
            }
        );
        // Slashes, spaces, and empty ids are rejected rather than treated as ids.
        for bad in ["4/2", "hapx://", "arkts x", "#x", "4#1#2"] {
            assert!(
                parse_doc_path(bad).is_err(),
                "unexpectedly accepted {bad:?}"
            );
        }
    }

    #[test]
    fn node_by_stem_resolves_pages_and_rejects_unknown_ids() {
        let tree = sample_tree();

        let located = tree.node_by_stem("INSTALL").unwrap();
        assert_eq!(located.address, "install");
        assert_eq!(located.node.name(), "安装");
        assert!(located.node.is_page());

        let error = tree.node_by_stem("no-such-page").unwrap_err().to_string();
        assert!(error.contains("`no-such-page`") && error.contains("does not exist"));
    }

    /// A category whose page ids are pure numbers, like Huawei release pages
    /// (e.g. `2600` for the `26.0.0` release notes).
    fn numeric_id_tree() -> DocTree {
        DocTree {
            url_base: String::new(),
            categories: vec![Category {
                slug: "docs-rn".to_owned(),
                title: "RN".to_owned(),
                tree: Node::Dir {
                    name: "发布说明".to_owned(),
                    children: vec![Node::Dir {
                        name: "版本".to_owned(),
                        children: vec![
                            Node::Page {
                                name: "26.0.0".to_owned(),
                                url: "/release/2600".to_owned(),
                                desc: String::new(),
                            },
                            Node::Page {
                                name: "26.0.1".to_owned(),
                                url: "/release/2601".to_owned(),
                                desc: String::new(),
                            },
                        ],
                    }],
                },
            }],
        }
    }

    #[test]
    fn numeric_page_ids_resolve_after_numeric_paths_fail() {
        let tree = numeric_id_tree();

        // The id is what `doc ls` displays, and it must round-trip: a single
        // number that names no category falls back to page-id resolution.
        let located = tree.resolve(&TreeLocator::Indices(vec![2599])).unwrap();
        assert_eq!(located.address, "2600");
        assert_eq!(located.node.name(), "26.0.0");

        // A valid category keeps its numeric interpretation.
        assert_eq!(
            tree.resolve(&TreeLocator::Indices(vec![0]))
                .unwrap()
                .address,
            "1"
        );
        // Multi-segment failures keep the numeric error instead of guessing.
        let error = tree
            .resolve(&TreeLocator::Indices(vec![0, 0, 99]))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("1.1.100") && error.contains("out of range"),
            "{error}"
        );
        // An unknown single number reports the numeric error, not an id miss.
        let error = tree
            .resolve(&TreeLocator::Indices(vec![9999 - 1]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("category 9999"), "{error}");

        // `doc fetch 2600` parity: resolve_node reaches the page by its id.
        let mut resolver = |_: &str| Ok(String::new());
        let node = resolve_node(&tree, &parse_doc_path("2600").unwrap(), &mut resolver).unwrap();
        assert_eq!(node.kind, DocKind::Page);
        assert_eq!(node.address, "2600");
        assert_eq!(node.name, "26.0.0");
    }

    #[test]
    fn completion_offers_numeric_ids_for_out_of_range_numbers() {
        let tree = numeric_id_tree();

        // Valid numeric prefixes keep completing directory children.
        assert_eq!(complete_paths(&tree, "1."), ["1.1"]);
        // Out-of-range single numbers complete as numeric page ids.
        assert_eq!(complete_paths(&tree, "2600"), ["2600"]);
        assert_eq!(complete_paths(&tree, "26"), ["2600", "2601"]);
        // An unknown numeric id completes to nothing.
        assert!(complete_paths(&tree, "9999").is_empty());
    }

    #[test]
    fn outline_completion_works_for_numeric_ids() {
        let tree = numeric_id_tree();
        let mut resolver = |url: &str| match url {
            "/release/2600" => Ok("# 26.0.0\n\n## 变更\n内容\n".to_owned()),
            other => Err(anyhow!("unexpected url {other}")),
        };

        assert_eq!(
            complete_paths_fetch(&tree, "2600#", &mut resolver),
            ["2600#1"]
        );
    }

    #[test]
    fn from_json_rejects_duplicate_page_ids() {
        let error = DocTree::from_json(
            r#"{"ub":"","c":[{"s":"a","t":"A","r":{"n":"r","k":[{"n":"x","u":"https://e.test/faq.md","d":""},{"n":"y","u":"https://e.test/other/faq.html","d":""}]}}]}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("`faq`") && error.contains("must be unique"),
            "{error}"
        );
    }

    #[test]
    fn page_urls_and_doc_uri_derive_from_page_urls() {
        let tree = sample_tree();
        let urls = page_urls(&tree);
        assert_eq!(urls.len(), 3);
        assert_eq!(urls.get("install"), Some(&"/install".to_owned()));
        assert_eq!(doc_uri("https://e.test/arkts-x.md"), "hapx://arkts-x");
        assert_eq!(doc_uri("https://e.test/"), "");
    }

    #[test]
    fn rewrite_doc_links_shortens_known_pages_only() {
        let pages = HashMap::from([
            (
                "arkts-light".to_owned(),
                "https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-light.md"
                    .to_owned(),
            ),
            (
                "install".to_owned(),
                "https://developer.huawei.com/consumer/cn/doc/guides/install.md".to_owned(),
            ),
        ]);
        let body = concat!(
            "相关页面：",
            "[开启沉浸光感](https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-light.md)\n",
            "[去扩展名链接](https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-light)\n",
            "[外部同名](https://other.example/install.md) 保留、",
            "[页内锚点](#setup) 保留、",
            "![图](arkts-light.png) 保留。\n",
            "```text\n[链接](https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-light.md)\n```\n",
            "    [链接](https://developer.huawei.com/consumer/cn/doc/guides/install.md)\n",
            "行内 `[代码](arkts-light.md)` 保留。\n",
        );
        let rewritten = rewrite_doc_links(body, &pages);
        assert!(
            rewritten.contains("[开启沉浸光感](hapx://arkts-light)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[去扩展名链接](hapx://arkts-light)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[外部同名](https://other.example/install.md)"),
            "{rewritten}"
        );
        assert!(rewritten.contains("[页内锚点](#setup)"), "{rewritten}");
        assert!(rewritten.contains("![图](arkts-light.png)"), "{rewritten}");
        // Code blocks and inline code keep their literal text.
        assert!(rewritten.contains("[链接](https://developer.huawei.com/consumer/cn/doc/harmonyos-guides/arkts-light.md)\n```"), "{rewritten}");
        assert!(
            rewritten
                .contains("[链接](https://developer.huawei.com/consumer/cn/doc/guides/install.md)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("`[代码](arkts-light.md)`"),
            "{rewritten}"
        );
    }

    /// The release-note links exactly as the official `apidiff-2600` body
    /// publishes them: the browser route, while the catalog stores the
    /// downloadable route (`.../doccenter-release-notes/<id>.md`).
    const APIDIFF_2600_BODY: &str = concat!(
        "# API变更清单\n",
        "\n",
        "* **[26.0.0 Release引入的API](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)**\n",
        "* **[26.0.0 Beta2引入的API](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7002)**\n",
        "* **[26.0.0 Beta1引入的API](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7001)**\n",
    );

    fn release_note_pages() -> HashMap<String, String> {
        let catalog = "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/";
        [
            "apidiff-2600",
            "apidiff-7001",
            "apidiff-7002",
            "apidiff-7003",
        ]
        .into_iter()
        .map(|id| (id.to_owned(), format!("{catalog}{id}.md")))
        .collect()
    }

    #[test]
    fn rewrites_the_verified_official_browser_path_family_alias() {
        let rewritten = rewrite_doc_links(APIDIFF_2600_BODY, &release_note_pages());

        assert_eq!(
            rewritten,
            concat!(
                "# API变更清单\n",
                "\n",
                "* **[26.0.0 Release引入的API](hapx://apidiff-7003)**\n",
                "* **[26.0.0 Beta2引入的API](hapx://apidiff-7002)**\n",
                "* **[26.0.0 Beta1引入的API](hapx://apidiff-7001)**\n",
            )
        );
    }

    #[test]
    fn alias_matching_keeps_the_fragment_and_query_contract() {
        let pages = release_note_pages();
        for destination in [
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003?from=notes",
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003#api",
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003.md",
        ] {
            let body = format!("[链接]({destination})\n");
            assert_eq!(
                rewrite_doc_links(&body, &pages),
                "[链接](hapx://apidiff-7003)\n",
                "{destination}"
            );
        }
    }

    #[test]
    fn keeps_links_that_are_not_the_verified_official_alias() {
        let pages = release_note_pages();
        // Each destination is one way the alias must refuse to widen: another
        // origin, a lookalike host, userinfo, a port, a non-official scheme,
        // another locale, an undeclared family, a same-named id in another
        // catalogue directory, an unlisted id, and a path that only *resolves*
        // into an official one.
        let mut pages = pages;
        pages.insert(
            "apidiff-7004".to_owned(),
            "https://developer.huawei.com/consumer/cn/doc/some-other-notes/apidiff-7004.md"
                .to_owned(),
        );
        for destination in [
            "https://other.example/cn/doc/harmonyos-releases/apidiff-7003",
            "https://developer.huawei.com.evil/consumer/cn/doc/harmonyos-releases/apidiff-7003",
            "https://developer.huawei.com@evil.test/consumer/cn/doc/harmonyos-releases/apidiff-7003",
            "https://developer.huawei.com:8443/consumer/cn/doc/harmonyos-releases/apidiff-7003",
            "http://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003",
            "https://developer.huawei.com/consumer/en/doc/harmonyos-releases/apidiff-7003",
            "https://developer.huawei.com/consumer/cn/doc/other-notes/apidiff-7003",
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/../doccenter-release-notes/apidiff-7003",
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-9999",
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7004",
            "https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7004.md",
        ] {
            let body = format!("[链接]({destination})\n");
            assert_eq!(rewrite_doc_links(&body, &pages), body, "{destination}");
        }
    }

    /// The alias rule must not widen what the printer rewrites: images, fenced
    /// and indented code, inline code (wherever its span starts), and
    /// intra-page anchors all keep their literal destination.
    #[test]
    fn alias_rewriting_keeps_images_code_and_exact_matches_intact() {
        let pages = release_note_pages();
        let body = concat!(
            "[精确匹配](https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-7003.md) 与 ",
            "[别名](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)\n",
            "![图](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003.png)\n",
            "```text\n[代码](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)\n```\n",
            "    [缩进代码](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)\n",
            "`[行内](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)`\n",
            "[锚点](#apidiff-7003) 保留。\n",
        );
        let rewritten = rewrite_doc_links(body, &pages);

        assert!(
            rewritten.contains("[精确匹配](hapx://apidiff-7003)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[别名](hapx://apidiff-7003)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(
                "![图](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003.png)"
            ),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(
                "```text\n[代码](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)\n```"
            ),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(
                "    [缩进代码](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)"
            ),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(
                "`[行内](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003)`"
            ),
            "{rewritten}"
        );
        assert!(rewritten.contains("[锚点](#apidiff-7003)"), "{rewritten}");
    }

    /// Inline code hides links wherever its span begins. The scanner advances
    /// to the nearest delimiter, so an opening backtick to the left of `](`
    /// must flip the span before the destination is considered.
    #[test]
    fn inline_code_hides_catalog_links_wherever_the_span_starts() {
        let pages = release_note_pages();
        let url =
            "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-7003.md";
        let body = format!(
            "`[行首]({url})` 保留\n\
             行中 `[行内]({url})` 保留\n\
             行尾 `[行内]({url})`\n\
             前缀 `[行内]({url})` [真实]({url})\n"
        );

        assert_eq!(
            rewrite_doc_links(&body, &pages),
            format!(
                "`[行首]({url})` 保留\n\
                 行中 `[行内]({url})` 保留\n\
                 行尾 `[行内]({url})`\n\
                 前缀 `[行内]({url})` [真实](hapx://apidiff-7003)\n"
            )
        );
    }

    /// The boundaries around an inline span must not swallow the rest of the
    /// line: an unclosed backtick protects its remainder, a `](` inside the
    /// span is literal, a link label may carry inline code, and a destination
    /// containing parentheses neither corrupts itself nor the link after it.
    /// Fenced code and images keep the existing protection.
    #[test]
    fn inline_code_boundaries_keep_links_literal_and_preserve_later_links() {
        let pages = release_note_pages();
        let url =
            "https://developer.huawei.com/consumer/cn/doc/doccenter-release-notes/apidiff-7003.md";
        let body = format!(
            "未闭合 `[行内]({url}) 到行尾\n\
             含分隔 `a](b` [真实]({url})\n\
             标签内 `内](字` 仍改写]({url})\n\
             ![图](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003.png) 与 `[行内]({url})` 紧邻\n\
             ```text\n\
             [代码]({url})\n\
             ```\n\
             外部 [带括号](https://other.example/a(b).md) [真实]({url})\n"
        );

        assert_eq!(
            rewrite_doc_links(&body, &pages),
            format!(
                "未闭合 `[行内]({url}) 到行尾\n\
                 含分隔 `a](b` [真实](hapx://apidiff-7003)\n\
                 标签内 `内](字` 仍改写](hapx://apidiff-7003)\n\
                 ![图](https://developer.huawei.com/consumer/cn/doc/harmonyos-releases/apidiff-7003.png) 与 `[行内]({url})` 紧邻\n\
                 ```text\n\
                 [代码]({url})\n\
                 ```\n\
                 外部 [带括号](https://other.example/a(b).md) [真实](hapx://apidiff-7003)\n"
            )
        );
    }
}
