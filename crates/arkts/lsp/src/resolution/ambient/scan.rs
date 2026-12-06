//! The lexical declaration walk (top-level, `declare global`, qualified
//! container members and same-file `extends`) plus the `ItemTree`-driven
//! re-export edge extraction.

use crate::analysis::item_tree::{ExportSource, ImportedName, ItemTree};
use crate::syntax::{ParseConfig, Token, TokenKind, lex, parse_with_config};

use super::heritage::*;
use super::model::*;

/// The local declarations, re-export edges and star specifiers of one
/// declaration file's text.
///
/// The local names are the lexer walk's ([`ambient_declarations`]); the
/// re-export table is the analysis layer's shared lowering
/// ([`ItemTree::lower`]) — the very table
/// [`crate::analysis::module_graph::ModuleGraph::resolve_export`] follows — so
/// the ambient path never re-derives an `export` clause.
///
/// # `type_only` is deliberately not consumed here
///
/// `entry.type_only` / `star.type_only` are read by the import catalog to decide
/// which **clause** an importer may legally spell; this scan answers a different
/// question — *which file declares this name* — so it records every row a
/// declaration file publishes, `type`-modified re-exports included (,
/// finding 1). Two reasons make that the correct reading rather than an
/// oversight:
///
/// * the scan is **space-agnostic by design**. It indexes the name, and the
///   consumer resolves the name to the declaration at the recorded span, where
///   the declaration's own spaces are known. Dropping a `type`-modified edge
///   would remove a **type** name (`export type { Shape as Alias }`) from the
///   discovery surface, so `let x: Alias` would stop resolving — the opposite of
///   what the modifier means;
/// * the scan runs **before the module graph**, over a flat candidate set, so it
///   cannot know whether a re-export *target* has any type meaning at all. It
///   has the clause's bit but not the declaration's spaces, and the only
///   narrowing it could apply (drop every `type`-modified edge) is the wrong
///   one.
///
/// The observable decision is pinned by
/// `tests/resolution/ambient_bootstrap.rs::star_and_type_only_reexports_are_indexed`.
pub(super) fn scan_ambient_text(
    text: &str,
    heritage_truncated: &mut bool,
    references_truncated: &mut bool,
) -> AmbientSurface {
    let mut heritage = Vec::new();
    let mut referenced = Vec::new();
    let mut declarations = ambient_declarations(
        text,
        &mut heritage,
        &mut referenced,
        heritage_truncated,
        references_truncated,
    );
    let parsed = parse_with_config(text, ParseConfig::arkts());
    let tree = ItemTree::lower(&parsed);
    let mut edges = Vec::new();
    for entry in &tree.exports {
        if entry.exported == "default" {
            continue;
        }
        match &entry.source {
            // A local alias (`export { X as Y }`) publishes `Y` at `X`'s own
            // declaration; the plain `export { X }` case already published `X`.
            ExportSource::Local(id) | ExportSource::DefaultReference(id) => {
                if let Some(item) = tree.get(*id)
                    && item.name.as_deref() != Some(entry.exported.as_str())
                    && !declarations
                        .iter()
                        .any(|declaration| declaration.name == entry.exported)
                {
                    declarations.push(AmbientDeclaration {
                        name: entry.exported.clone(),
                        range: item.name_range,
                        kind: "alias".to_string(),
                    });
                }
            }
            ExportSource::ReExport {
                specifier,
                imported,
                ..
            } => edges.push(AmbientEdge {
                exported: entry.exported.clone(),
                specifier: specifier.clone(),
                imported: imported.clone(),
            }),
            ExportSource::Import(id) => {
                let Some(binding) = tree.import(*id) else {
                    continue;
                };
                let imported = match &binding.imported {
                    ImportedName::Named { name, .. } => name.clone(),
                    ImportedName::Default => "default".to_string(),
                    // A namespace binding forwards the whole module, which has
                    // no single name to index.
                    ImportedName::Namespace => continue,
                };
                edges.push(AmbientEdge {
                    exported: entry.exported.clone(),
                    specifier: binding.specifier.clone(),
                    imported,
                });
            }
            // `export * as ns from 'spec'` publishes a module object, not a
            // declaration; it contributes no ambient name.
            ExportSource::Star { .. } => {}
        }
    }
    // Every star specifier is recorded, `export type * from` included: the
    // index is space-agnostic (see the function's docs), and the target file is
    // itself a candidate whose declarations are indexed directly, so the star
    // only ever adds aliases a type position may still name.
    let stars = tree
        .stars
        .iter()
        .map(|star| star.specifier.clone())
        .collect();
    AmbientSurface {
        declarations,
        heritage,
        referenced,
        edges,
        stars,
    }
}

/// Whether an external module can augment the global namespace. The same
/// lexical owner that reads `declare global` recognizes UMD global exports;
/// comments and strings cannot introduce either form.
pub fn has_global_augmentation(text: &str) -> bool {
    let lexed = lex(text);
    let tokens = &lexed.tokens;
    (0..tokens.len()).any(|index| {
        token_text(text, &tokens[index]) == "declare" && declare_global_follows(text, tokens, index)
            || tokens.get(index..index + 3).is_some_and(|group| {
                group
                    .iter()
                    .map(|token| token_text(text, token))
                    .eq(["export", "as", "namespace"])
            })
    })
}

/// The declaration names of one declaration file's text, in source order and
/// deduplicated: the top-level declarations, the members of a top-level
/// `declare global { ... }` block, and the **qualified** members of a
/// namespace/class/interface body (including the same-file `extends` bases'
/// members, bounded by [`MAX_AMBIENT_HERITAGE_DEPTH`]).
///
/// The walk is defined in the module docs: it tracks brace, parenthesis and
/// bracket depth and takes the identifier token that directly follows a
/// declaration keyword (or that starts a class/interface member). A declaration
/// whose name is not an identifier token (`declare module "x"`, destructuring,
/// `export * from`) contributes nothing.
pub fn declared_ambient_names(text: &str) -> Vec<AmbientDeclaration> {
    let mut heritage_truncated = false;
    let mut heritage = Vec::new();
    let mut referenced = Vec::new();
    let mut references_truncated = false;
    ambient_declarations(
        text,
        &mut heritage,
        &mut referenced,
        &mut heritage_truncated,
        &mut references_truncated,
    )
}

/// [`declared_ambient_names`] with the heritage-bound observation.
pub(super) fn ambient_declarations(
    text: &str,
    heritage: &mut Vec<String>,
    referenced: &mut Vec<String>,
    heritage_truncated: &mut bool,
    references_truncated: &mut bool,
) -> Vec<AmbientDeclaration> {
    let lexed = lex(text);
    let tokens = &lexed.tokens;
    let mut out: Vec<AmbientDeclaration> = Vec::new();
    let mut containers: Vec<Container> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut global_depth: Option<usize> = None;
    let mut pending: Option<Pending> = None;
    let mut index = 0usize;
    while index < tokens.len() {
        let token = &tokens[index];
        match token.kind {
            TokenKind::LBrace => {
                depth += 1;
                if let Some(pending) = pending.take() {
                    let bases = header_bases(text, tokens, pending.header, index);
                    // The file's heritage reference list, deduplicated in
                    // source order and bounded; the loader's bootstrap plan
                    // follows it across files.
                    for base in &bases {
                        if heritage.iter().any(|held| held == base) {
                            continue;
                        }
                        if heritage.len() >= MAX_AMBIENT_HERITAGE_REFERENCES {
                            *heritage_truncated = true;
                            break;
                        }
                        heritage.push(base.clone());
                    }
                    containers.push(Container {
                        body_depth: depth,
                        qualified: pending.qualified,
                        kind: pending.kind,
                        members: Vec::new(),
                        bases,
                    });
                    stack.push(containers.len() - 1);
                }
                index += 1;
                continue;
            }
            TokenKind::RBrace => {
                if stack
                    .last()
                    .is_some_and(|container| containers[*container].body_depth == depth)
                {
                    stack.pop();
                }
                if global_depth == Some(depth) {
                    global_depth = None;
                }
                depth = depth.saturating_sub(1);
                index += 1;
                continue;
            }
            TokenKind::LParen => {
                paren += 1;
                index += 1;
                continue;
            }
            TokenKind::RParen => {
                paren = paren.saturating_sub(1);
                index += 1;
                continue;
            }
            TokenKind::LBracket => {
                bracket += 1;
                index += 1;
                continue;
            }
            TokenKind::RBracket => {
                bracket = bracket.saturating_sub(1);
                index += 1;
                continue;
            }
            TokenKind::Ident => {}
            _ => {
                index += 1;
                continue;
            }
        }
        let word = token_text(text, token);
        // The file's type-name candidates, collected in this same walk: a
        // capitalized dotted identifier that is not a member position
        // (`foo.Type`). The bootstrap plan filters this list down to the names
        // the ambient index declares as `type` aliases and publishes their
        // declaring files (the alias closure).
        if matches!(token.kind, TokenKind::Ident)
            && word.starts_with(|c: char| c.is_ascii_uppercase())
            && !index.checked_sub(1).is_some_and(|previous| {
                matches!(
                    tokens[previous].kind,
                    TokenKind::Dot | TokenKind::QuestionDot
                )
            })
        {
            collect_type_name(text, tokens, &mut index, referenced, references_truncated);
        }
        // `declare global { ... }` opens a block whose members are globals.
        if word == "declare" && declare_global_follows(text, tokens, index) {
            global_depth = Some(depth + 1);
            depth += 1;
            index += 3;
            continue;
        }
        let current = stack
            .last()
            .copied()
            .filter(|container| containers[*container].body_depth == depth);
        let top_level = depth == 0 || global_depth == Some(depth);
        let prefix = current.map(|container| containers[container].qualified.clone());
        if (top_level || current.is_some())
            && DECL_KEYWORDS.contains(&word)
            && let Some(name_token) = tokens.get(index + 1)
            && name_token.kind == TokenKind::Ident
        {
            let name = token_text(text, name_token).to_string();
            let qualified = qualify(prefix.as_deref(), &name);
            emit(&mut out, &qualified, word, name_token.range);
            if let Some(container) = current {
                containers[container]
                    .members
                    .push((qualified.clone(), name_token.range));
            }
            if CONTAINER_KEYWORDS.contains(&word) {
                pending = Some(Pending {
                    qualified,
                    kind: if word == "namespace" || word == "module" {
                        ContainerKind::Namespace
                    } else {
                        ContainerKind::Type
                    },
                    header: index,
                });
            }
        } else if let Some(container) = current
            && containers[container].kind == ContainerKind::Type
            && paren == 0
            && bracket == 0
            && is_member_name(word)
            && tokens.get(index + 1).is_some_and(|next| {
                matches!(
                    next.kind,
                    TokenKind::LParen
                        | TokenKind::Lt
                        | TokenKind::Colon
                        | TokenKind::Question
                        | TokenKind::Exclamation
                )
            })
        {
            let qualified = qualify(Some(&containers[container].qualified), word);
            emit(&mut out, &qualified, "member", token.range);
            containers[container].members.push((qualified, token.range));
        }
        index += 1;
    }
    expand_heritage(&mut containers, &mut out, heritage_truncated);
    out
}

/// Record the capitalized dotted identifier starting at `*index` as a
/// **candidate** type name of this file, and advance `*index` past it.
///
/// A `.`-separated chain is one name (`ohos.Want`), so a member position is
/// folded into its head instead of being recorded on its own. Names are
/// deduplicated in source order and bounded by [`MAX_AMBIENT_TYPE_REFERENCES`];
/// hitting the bound records `truncated` instead of contributing a silently
/// short list.
fn collect_type_name(
    text: &str,
    tokens: &[Token],
    index: &mut usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
) {
    let mut name = token_text(text, &tokens[*index]).to_string();
    let mut cursor = *index + 1;
    while cursor + 1 < tokens.len()
        && matches!(tokens[cursor].kind, TokenKind::Dot | TokenKind::QuestionDot)
        && tokens[cursor + 1].kind == TokenKind::Ident
    {
        name.push('.');
        name.push_str(token_text(text, &tokens[cursor + 1]));
        cursor += 2;
    }
    *index = cursor - 1;
    if out.iter().any(|held| held == &name) {
        return;
    }
    if out.len() >= MAX_AMBIENT_TYPE_REFERENCES {
        *truncated = true;
        return;
    }
    out.push(name);
}

/// Whether `word` may be a class/interface member name.
pub(super) fn is_member_name(word: &str) -> bool {
    !word.is_empty()
        && !MEMBER_STOPWORDS.contains(&word)
        && !DECL_KEYWORDS.contains(&word)
        && !CONTAINER_KEYWORDS.contains(&word)
}

/// `name` under `prefix`, or `name` at the top level.
pub(super) fn qualify(prefix: Option<&str>, name: &str) -> String {
    match prefix {
        Some(prefix) if !prefix.is_empty() => format!("{prefix}.{name}"),
        _ => name.to_string(),
    }
}

/// The dotted base names of the `extends` clause between token indices `start`
/// (the declaration keyword) and `end` (its body `{`).
pub(super) fn header_bases(text: &str, tokens: &[Token], start: usize, end: usize) -> Vec<String> {
    let mut bases = Vec::new();
    let mut index = start;
    while index < end {
        if tokens[index].kind == TokenKind::Ident
            && token_text(text, &tokens[index]) == "implements"
        {
            break;
        }
        if tokens[index].kind == TokenKind::Ident && token_text(text, &tokens[index]) == "extends" {
            index += 1;
            while index < end {
                if tokens[index].kind != TokenKind::Ident {
                    break;
                }
                let mut name = token_text(text, &tokens[index]).to_string();
                index += 1;
                while index + 1 < end
                    && tokens[index].kind == TokenKind::Dot
                    && tokens[index + 1].kind == TokenKind::Ident
                {
                    name.push('.');
                    name.push_str(token_text(text, &tokens[index + 1]));
                    index += 2;
                }
                if !name.is_empty() {
                    bases.push(name);
                }
                // Skip type arguments (`Base<Arg>`).
                if index < end && tokens[index].kind == TokenKind::Lt {
                    let mut depth = 0usize;
                    while index < end {
                        match tokens[index].kind {
                            TokenKind::Lt => depth += 1,
                            TokenKind::Gt => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    index += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        index += 1;
                    }
                }
                if index < end && tokens[index].kind == TokenKind::Comma {
                    index += 1;
                    continue;
                }
                break;
            }
            break;
        }
        index += 1;
    }
    bases
}

/// The source text of one token.
pub(super) fn token_text<'a>(text: &'a str, token: &crate::syntax::Token) -> &'a str {
    &text[usize::from(token.range.start())..usize::from(token.range.end())]
}

/// Whether the tokens at `index` are `declare global {` — the one block whose
/// members are globals in addition to the file's own top level.
pub(super) fn declare_global_follows(
    text: &str,
    tokens: &[crate::syntax::Token],
    index: usize,
) -> bool {
    let Some(next) = tokens.get(index + 1) else {
        return false;
    };
    if next.kind != TokenKind::Ident || token_text(text, next) != "global" {
        return false;
    }
    tokens
        .get(index + 2)
        .is_some_and(|brace| brace.kind == TokenKind::LBrace)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::*;
    use super::*;
    use crate::base_db::{MemLoaderIo, SeamView};
    use crate::text::TextRange;

    pub(super) fn range_of(text: &str, needle: &str) -> TextRange {
        let start = text.find(needle).expect("the needle is present");
        TextRange::new(
            u32::try_from(start).expect("small fixture").into(),
            u32::try_from(start + needle.len())
                .expect("small fixture")
                .into(),
        )
    }

    pub(super) fn names_of(text: &str) -> Vec<String> {
        declared_ambient_names(text)
            .into_iter()
            .map(|declaration| declaration.name)
            .collect()
    }

    #[test]
    pub(super) fn a_declaration_file_names_its_top_level_declarations() {
        let text = "export interface Resource { id: number; }\n\
                    declare const Text: TextInterface;\n\
                    declare function make(): void;\n\
                    declare namespace hilog { function info(tag: string): void; }\n\
                    pub(super) type Alias = Resource;\n";
        assert_eq!(
            names_of(text),
            vec![
                "Resource",
                "Resource.id",
                "Text",
                "make",
                "hilog",
                "hilog.info",
                "Alias"
            ],
            "source order; a namespace member is published qualified"
        );
    }

    #[test]
    pub(super) fn declare_global_members_are_globals_and_nested_members_are_qualified() {
        let text = "declare global {\n\
                    \x20 interface Window { x: number; }\n\
                    \x20 namespace Nested { function inner(): void; }\n\
                    }\n\
                    interface Outside { }\n";
        assert_eq!(
            names_of(text),
            vec!["Window", "Window.x", "Nested", "Nested.inner", "Outside"],
            "the block's own members are globals; `inner` is published as `Nested.inner`"
        );
    }

    #[test]
    pub(super) fn namespace_members_are_published_as_qualified_names() {
        let text = "declare namespace ohos {\n\
                    \x20 interface Want { bundleName: string; }\n\
                    \x20 namespace ability { interface Info { }\n }\n\
                    }\n";
        assert_eq!(
            names_of(text),
            vec![
                "ohos",
                "ohos.Want",
                "ohos.Want.bundleName",
                "ohos.ability",
                "ohos.ability.Info"
            ],
            "nested namespaces publish their members under the qualified path"
        );
    }

    #[test]
    pub(super) fn class_and_interface_members_include_same_file_extends_bases() {
        let text = "interface Base { id: number; }\n\
                    interface Leaf extends Base { name: string; }\n\
                    declare class Box { value: number; open(): void; }\n";
        assert_eq!(
            names_of(text),
            vec![
                "Base",
                "Base.id",
                "Leaf",
                "Leaf.name",
                "Box",
                "Box.value",
                "Box.open",
                "Leaf.id"
            ],
            "own members first, then the same-file base's members"
        );
    }

    #[test]
    pub(super) fn merged_declarations_keep_their_first_span_and_no_duplicate() {
        let text = "interface Merged { a: number; }\ninterface Merged { b: number; }\n";
        let declarations = declared_ambient_names(text);
        let merged: Vec<&AmbientDeclaration> = declarations
            .iter()
            .filter(|declaration| declaration.name == "Merged")
            .collect();
        assert_eq!(merged.len(), 1, "one group head per name");
        assert_eq!(
            merged[0].range,
            range_of(text, "Merged"),
            "the first declaration's span is the group identity"
        );
    }

    #[test]
    pub(super) fn a_name_is_not_read_from_a_string_a_comment_or_a_member_position() {
        let text = "const label = 'Text';\n\
                    // interface Commented { }\n\
                    /* const Other = 1; */\n\
                    pub(super) const value = holder.Column;\n";
        assert_eq!(
            names_of(text),
            vec!["label".to_string(), "value".to_string()],
            "only the two real declarations; the string, the two comments and \
             the member position contribute nothing"
        );
    }

    #[test]
    pub(super) fn the_scan_reports_a_truncated_budget_and_unreadable_candidates() {
        let io = MemLoaderIo::new();
        io.add_file("/sdk/a.d.ts", "declare const A: number;\n")
            .add_file("/sdk/b.d.ts", "declare const B: number;\n");
        io.fail("/sdk/b.d.ts", "unreadable");
        let files = vec![PathBuf::from("/sdk/a.d.ts"), PathBuf::from("/sdk/b.d.ts")];
        let index = AmbientNameIndex::scan(&SeamView::new(&io), &files, Vec::new());
        assert_eq!(index.len(), 1);
        assert!(index.get("A").is_some());
        assert!(index.get("B").is_none(), "the failed read declares nothing");
        assert_eq!(index.discovery().candidates, 2);
        assert_eq!(index.discovery().scanned, 1);
        assert_eq!(
            index.discovery().unreadable,
            vec![PathBuf::from("/sdk/b.d.ts")]
        );
        assert!(
            !index.is_complete(),
            "an unreadable candidate makes absence unknown, not proven"
        );
    }

    #[test]
    pub(super) fn the_file_budget_cuts_the_scan_and_says_so() {
        let io = MemLoaderIo::new();
        let mut files = Vec::new();
        for index in 0..(MAX_AMBIENT_SCAN_FILES + 3) {
            let path = PathBuf::from(format!("/sdk/c{index}.d.ts"));
            io.add_file(path.clone(), format!("declare const C{index}: number;\n"));
            files.push(path);
        }
        let index = AmbientNameIndex::scan(&SeamView::new(&io), &files, Vec::new());
        assert_eq!(index.len(), MAX_AMBIENT_SCAN_FILES);
        assert_eq!(index.discovery().scanned, MAX_AMBIENT_SCAN_FILES);
        assert!(index.discovery().truncated);
        assert!(!index.is_complete());
        assert!(
            index.get(&format!("C{MAX_AMBIENT_SCAN_FILES}")).is_none(),
            "the cut names are absent from the index, and the discovery says why"
        );
    }

    #[test]
    pub(super) fn a_reexport_chain_is_followed_and_the_declaration_is_the_canonical_site() {
        let io = MemLoaderIo::new();
        io.add_file(
            "/sdk/a.d.ts",
            "export { Want as NamedWant } from './b';\nexport * from './c';\n",
        )
        .add_file("/sdk/b.d.ts", "export interface Want { id: number; }\n")
        .add_file("/sdk/c.d.ts", "export interface FromC { }\n");
        let files = vec![
            PathBuf::from("/sdk/a.d.ts"),
            PathBuf::from("/sdk/b.d.ts"),
            PathBuf::from("/sdk/c.d.ts"),
        ];
        let index = AmbientNameIndex::scan(&SeamView::new(&io), &files, Vec::new());
        assert!(index.is_complete(), "{:?}", index.discovery());
        assert_eq!(
            index.get("NamedWant").map(|(path, _)| path),
            Some(Path::new("/sdk/b.d.ts")),
            "the alias points at the declaration, not the barrel"
        );
        assert!(
            index.get("FromC").is_some(),
            "`export * from` publishes the target's names"
        );
    }

    #[test]
    pub(super) fn a_cyclic_barrel_terminates_without_incompleteness() {
        let io = MemLoaderIo::new();
        io.add_file("/sdk/a.d.ts", "export * from './b';\n")
            .add_file("/sdk/b.d.ts", "export * from './a';\n")
            .add_file(
                "/sdk/c.d.ts",
                "export { C } from './a';\nexport const C = 1;\n",
            );
        let files = vec![
            PathBuf::from("/sdk/a.d.ts"),
            PathBuf::from("/sdk/b.d.ts"),
            PathBuf::from("/sdk/c.d.ts"),
        ];
        let index = AmbientNameIndex::scan(&SeamView::new(&io), &files, Vec::new());
        assert!(
            index.is_complete(),
            "a lexical re-export cycle is not a truncation: {:?}",
            index.discovery()
        );
        assert_eq!(
            index.get("C").map(|(path, _)| path),
            Some(Path::new("/sdk/c.d.ts"))
        );
    }

    #[test]
    pub(super) fn an_unreadable_reexport_target_makes_the_surface_incomplete() {
        let io = MemLoaderIo::new();
        io.add_file("/sdk/a.d.ts", "export { X } from './b';\n")
            .add_file("/sdk/b.d.ts", "export interface X { }\n");
        io.fail("/sdk/b.d.ts", "unreadable");
        let files = vec![PathBuf::from("/sdk/a.d.ts"), PathBuf::from("/sdk/b.d.ts")];
        let index = AmbientNameIndex::scan(&SeamView::new(&io), &files, Vec::new());
        assert!(
            index.get("X").is_none(),
            "a re-export whose target was unreadable cannot fabricate a declaration"
        );
        assert!(!index.is_complete(), "the unreadable target is recorded");
    }

    #[test]
    pub(super) fn an_unlistable_area_makes_the_surface_incomplete() {
        let io = MemLoaderIo::new();
        io.add_file("/sdk/a.d.ts", "declare const A: number;\n");
        let index = AmbientNameIndex::scan(
            &SeamView::new(&io),
            &[PathBuf::from("/sdk/a.d.ts")],
            vec![PathBuf::from("/sdk/component")],
        );
        assert!(index.get("A").is_some());
        assert!(!index.is_complete());
        assert_eq!(
            index.discovery().unlistable,
            vec![PathBuf::from("/sdk/component")]
        );
    }

    #[test]
    pub(super) fn a_malformed_candidate_keeps_its_readable_names_and_reports_the_corruption() {
        let io = MemLoaderIo::new();
        // The first declaration lexes cleanly; the unterminated string makes the
        // file's text itself untrustworthy from that point on.
        io.add_file(
            "/sdk/broken.d.ts",
            "declare const Fine: number;\nconst tail = 'unterminated\n",
        );
        let index = AmbientNameIndex::scan(
            &SeamView::new(&io),
            &[PathBuf::from("/sdk/broken.d.ts")],
            Vec::new(),
        );
        assert!(
            index.get("Fine").is_some(),
            "a malformed file still contributes what it did declare"
        );
        assert_eq!(
            index.discovery().corrupt,
            vec![PathBuf::from("/sdk/broken.d.ts")]
        );
        assert!(
            !index.is_complete(),
            "what the rest of a malformed file declares is unknown, not absent"
        );
    }

    #[test]
    pub(super) fn a_cyclic_or_self_referential_declaration_terminates_and_completes() {
        // The scan is flat by construction: it never follows a type reference,
        // so a cycle between declarations cannot make it recurse, and the names
        // it does declare are read normally.
        let io = MemLoaderIo::new();
        io.add_file(
            "/sdk/cyclic.d.ts",
            "type Alpha = Beta;\ntype Beta = Alpha;\ninterface Node { next: Node; }\n",
        );
        let index = AmbientNameIndex::scan(
            &SeamView::new(&io),
            &[PathBuf::from("/sdk/cyclic.d.ts")],
            Vec::new(),
        );
        let mut names = index.names();
        names.sort();
        assert_eq!(names, vec!["Alpha", "Beta", "Node", "Node.next"]);
        assert!(index.is_complete());
    }

    #[test]
    pub(super) fn an_empty_surface_is_complete_and_the_first_file_wins_deterministically() {
        let io = MemLoaderIo::new();
        io.add_file("/sdk/one.d.ts", "declare const Shared: number;\n")
            .add_file("/sdk/two.d.ts", "declare const Shared: number;\n");
        let files = vec![
            PathBuf::from("/sdk/one.d.ts"),
            PathBuf::from("/sdk/two.d.ts"),
        ];
        let index = AmbientNameIndex::scan(&SeamView::new(&io), &files, Vec::new());
        assert_eq!(
            index.get("Shared").map(|(path, _)| path),
            Some(Path::new("/sdk/one.d.ts")),
            "the first file in the recorded (sorted) order wins"
        );
        assert_eq!(
            index.declarations_of("Shared").len(),
            2,
            "the merged group keeps both declaration sites"
        );
        assert!(index.is_complete());
        assert!(AmbientNameIndex::empty().is_complete());
        assert!(AmbientNameIndex::empty().is_empty());
    }
}
