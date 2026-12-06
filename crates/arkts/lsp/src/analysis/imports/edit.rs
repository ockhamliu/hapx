//! The one import edit planner: how a name is added to a document.
//!
//! Completion and the automatic-import quickfix both come through here, so an
//! accepted auto-import completion and a quickfix for the same name produce
//! **the same** edit — one rule for the anchor, the merge, the alias, the quote
//! style and the line ending.
//!
//! # Decisions, in order
//!
//! 1. a name already imported from this specifier is [`ImportEditResult::AlreadyImported`];
//! 2. a compatible named clause of the same specifier is **merged** into
//!    (`import { A } from 'm'` + `B` → `import { A, B } from 'm'`);
//! 3. a same-specifier clause with a default binding takes the named import
//!    beside it (`import D from 'm'` + `B` → `import D, { B } from 'm'`), and a
//!    default import joins a non-type-only named clause the same way;
//! 4. a local-name collision takes a legal alias (`B as B_1`), and a collision
//!    that cannot be resolved within [`MAX_ALIAS_ATTEMPTS`] refuses the edit
//!    rather than producing a duplicate binding;
//! 5. otherwise a new declaration is inserted after the shebang and the
//!    leading import block, before every other statement.
//!
//! The clause's `type` modifier is part of the compatibility test: a value
//! import is never merged into an `import type` clause, and a type-only import
//! never into an ordinary one. The inserted declaration is spelled with the
//! file's own quote character, semicolon habit and line ending.
//!
//! # Ranges
//!
//! Every range is a byte [`TextRange`] into the caret document's text; the
//! feature layer projects them to UTF-16 LSP positions
//! ([`to_lsp_range`](crate::features::lsp_projection::to_lsp_range)). A plan is
//! either a single merge/replacement or a single insertion, so the edits it
//! returns never overlap one another, and the completion projection's primary
//! edit (the identifier) is checked against them before an item is built.

use std::cell::OnceCell;
use std::collections::HashSet;

use super::catalog::ImportForm;
use crate::analysis::item_tree::{ImportBinding, ImportedName, ItemTree};
use crate::syntax::ast::{Item, ItemKind};
use crate::text::{TextPosition, TextRange};

/// How many `name_1`, `name_2`, … aliases one collision may try before the
/// planner refuses the edit.
pub const MAX_ALIAS_ATTEMPTS: usize = 64;

/// One edit the planner would apply: replace `range` with `new_text`. An empty
/// range is an insertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedEdit {
    pub range: TextRange,
    pub new_text: String,
}

impl PlannedEdit {}

/// One planned import: the edit to apply and what the planner decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportEditPlan {
    /// The primary edit: the identifier replacement (completion) or the import
    /// edit itself (quickfix).
    pub primary: PlannedEdit,
    /// The remaining edits, none overlapping [`primary`](Self::primary).
    pub additional: Vec<PlannedEdit>,
}

/// A completion item's plan: replace the typed name, then add the import.
pub fn edit_plan(replace: TextRange, local_name: &str, import: PlannedEdit) -> ImportEditPlan {
    ImportEditPlan {
        primary: PlannedEdit {
            range: replace,
            new_text: local_name.to_string(),
        },
        additional: vec![import],
    }
}

/// What the planner did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportEditResult {
    /// A new declaration is inserted.
    Added,
    /// The name joins an existing clause of the same specifier.
    Merged,
    /// The exported name is already pulled from this specifier, under `local`.
    AlreadyImported { local: String },
    /// The local name is taken and no free alias was found within the attempt
    /// budget.
    LocalConflict { local: String },
}

/// The planner's answer: the edits (empty for a refusal) and what happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportOutcome {
    pub edits: Vec<PlannedEdit>,
    pub result: ImportEditResult,
    /// The local name the edit binds: the requested one, or a legal alias when
    /// that one was taken.
    pub local_name: String,
    /// Whether [`local_name`](Self::local_name) is an alias of the exported
    /// name (the clause spells `Exported as local`).
    pub aliased: bool,
}

/// One import the planner is asked to add.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRequest {
    /// The verified module specifier.
    pub specifier: String,
    /// The name the import pulls from that module.
    pub exported_name: String,
    /// The local name to bind (the exported name unless the caller asked for
    /// something else).
    pub local_name: String,
    /// The clause form.
    pub form: ImportForm,
}

impl ImportRequest {
    /// A named import of `name`.
    pub fn named(specifier: impl Into<String>, name: impl Into<String>) -> ImportRequest {
        let name = name.into();
        ImportRequest {
            specifier: specifier.into(),
            exported_name: name.clone(),
            local_name: name,
            form: ImportForm::Named,
        }
    }

    /// A default import binding `local`.
    pub fn default(specifier: impl Into<String>, local: impl Into<String>) -> ImportRequest {
        ImportRequest {
            specifier: specifier.into(),
            exported_name: "default".to_string(),
            local_name: local.into(),
            form: ImportForm::Default,
        }
    }
}

/// The one entry point: the edit that adds `request` to `text`, or a refusal.
///
/// `items` is the file's AST outline (the import anchor and the style witness
/// read it), `tree` its ItemTree (the clause table), and `taken` every local
/// name the file already binds. All three are pure values; nothing here reads a
/// file.
pub fn import_edit(
    text: &str,
    items: &[Item],
    tree: &ItemTree,
    request: &ImportRequest,
    taken: &HashSet<String>,
) -> ImportOutcome {
    ImportEditContext::new(text, items, tree, taken).plan(request)
}

/// Request-local import planning over one immutable document. Insertion style
/// and anchor are discovered only if needed, and shared by all candidates.
/// Plans are alternatives against the same text, not sequential mutations.
pub struct ImportEditContext<'a> {
    text: &'a str,
    items: &'a [Item],
    tree: &'a ItemTree,
    taken: &'a HashSet<String>,
    insertion: OnceCell<(usize, ImportStyle)>,
}

impl<'a> ImportEditContext<'a> {
    pub fn new(
        text: &'a str,
        items: &'a [Item],
        tree: &'a ItemTree,
        taken: &'a HashSet<String>,
    ) -> Self {
        Self {
            text,
            items,
            tree,
            taken,
            insertion: OnceCell::new(),
        }
    }

    pub fn plan(&self, request: &ImportRequest) -> ImportOutcome {
        let Self {
            text, tree, taken, ..
        } = self;
        let type_only = request.form.is_type_only();
        // 1. Already imported from this specifier?
        for clause in tree
            .import_clauses
            .iter()
            .filter(|clause| clause.specifier == request.specifier)
        {
            for binding in &clause.bindings {
                match (&binding.imported, request.form.is_default()) {
                    (ImportedName::Named { name, .. }, _) if *name == request.exported_name => {
                        return ImportOutcome {
                            edits: Vec::new(),
                            result: ImportEditResult::AlreadyImported {
                                local: binding.binding.clone(),
                            },
                            local_name: binding.binding.clone(),
                            aliased: false,
                        };
                    }
                    (ImportedName::Default, true) => {
                        return ImportOutcome {
                            edits: Vec::new(),
                            result: ImportEditResult::AlreadyImported {
                                local: binding.binding.clone(),
                            },
                            local_name: binding.binding.clone(),
                            aliased: false,
                        };
                    }
                    _ => {}
                }
            }
        }
        // 4. Local-name collision: take a legal alias, or refuse.
        let (local_name, aliased) = match free_local_name(request, taken) {
            Some(chosen) => chosen,
            None => {
                return ImportOutcome {
                    edits: Vec::new(),
                    result: ImportEditResult::LocalConflict {
                        local: request.local_name.clone(),
                    },
                    local_name: request.local_name.clone(),
                    aliased: false,
                };
            }
        };
        let entry = if request.form.is_default() {
            // A default binding spells only the local name: `import widget from …`.
            local_name.clone()
        } else if aliased {
            format!("{} as {}", request.exported_name, local_name)
        } else {
            request.exported_name.clone()
        };

        // 2/3. Merge into an existing compatible clause of the same specifier.
        if let Some(edit) = merge_edit(text, tree, request, &entry, type_only) {
            return ImportOutcome {
                edits: vec![edit],
                result: ImportEditResult::Merged,
                local_name,
                aliased,
            };
        }
        // 5. A new declaration.
        let (offset, style) = *self.insertion.get_or_init(|| {
            let (offset, last_import) = import_anchor(self.text, self.items);
            (offset, ImportStyle::of(self.text, last_import))
        });
        let line = import_line(&entry, request, &style);
        let new_text = insertion_text_with_newline(text, offset, &line, style.newline);
        let edit = PlannedEdit {
            range: TextRange::empty(TextPosition::from(offset as u32)),
            new_text,
        };
        ImportOutcome {
            edits: vec![edit],
            result: ImportEditResult::Added,
            local_name,
            aliased,
        }
    }
}

/// The merge edit for a compatible existing clause, if one exists.
fn merge_edit(
    text: &str,
    tree: &ItemTree,
    request: &ImportRequest,
    entry: &str,
    type_only: bool,
) -> Option<PlannedEdit> {
    let clause = tree
        .import_clauses
        .iter()
        .find(|clause| clause.specifier == request.specifier && clause.type_only == type_only)?;
    if request.form.is_default() {
        // A default joins a named clause by inserting `Local, ` before the
        // brace: `import { A } from 'm'` -> `import D, { A } from 'm'`.
        let brace = clause.brace_range?;
        if type_only {
            // `import type D, { A } from 'm'` is a form this planner does not
            // risk emitting; the caller falls back to a fresh declaration.
            return None;
        }
        return Some(PlannedEdit {
            range: TextRange::empty(brace.start()),
            new_text: format!("{}, ", request.local_name),
        });
    }
    let Some(brace) = clause.brace_range else {
        // A default-only clause takes the named list beside its default
        // (`import D from 'm'` -> `import D, { A } from 'm'`). A namespace
        // clause (`import * as ns from 'm'`) cannot hold a named list, so the
        // caller falls back to a fresh declaration.
        let default = clause.default_binding_range?;
        return Some(PlannedEdit {
            range: TextRange::empty(default.end()),
            new_text: format!(", {{ {entry} }}"),
        });
    };
    if clause.bindings.is_empty() {
        // `import {} from 'm'` -> `import { A } from 'm'`: insert just after
        // the opening brace.
        return Some(PlannedEdit {
            range: TextRange::empty(TextPosition::from(u32::from(brace.start()) + 1)),
            new_text: format!(" {entry} "),
        });
    }
    // The insertion point is the end of the clause's last binding, so the
    // existing spacing before `}` is preserved.
    let last_end = clause
        .bindings
        .iter()
        .map(|binding: &ImportBinding| {
            binding
                .binding_range
                .end()
                .max(binding.imported_name_range().end())
        })
        .max()
        .unwrap_or(brace.start());
    let before = text
        .get(u32::from(last_end) as usize..u32::from(brace.end()).saturating_sub(1) as usize)
        .unwrap_or("");
    // A trailing comma already separates the entries.
    let new_text = if before.trim_end().ends_with(',') {
        format!(" {entry}")
    } else {
        format!(", {entry}")
    };
    Some(PlannedEdit {
        range: TextRange::empty(last_end),
        new_text,
    })
}

/// The local name the edit binds: `request.local_name` when it is free, else
/// the first free `name_N`, else `None` (the planner refuses).
fn free_local_name(request: &ImportRequest, taken: &HashSet<String>) -> Option<(String, bool)> {
    if !taken.contains(&request.local_name) {
        return Some((request.local_name.clone(), false));
    }
    for attempt in 1..=MAX_ALIAS_ATTEMPTS {
        let candidate = format!("{}_{attempt}", request.local_name);
        if !taken.contains(&candidate) {
            return Some((candidate, true));
        }
    }
    None
}

/// The insertion point of a new import line and the span of the last leading
/// import (the file's import-style witness): after the shebang and after the
/// block of leading imports, directly before the first other item — so a
/// leading comment keeps the first line and the import always precedes every
/// statement, even in a file that keeps imports and statements on one line.
pub fn import_anchor(text: &str, items: &[Item]) -> (usize, Option<TextRange>) {
    let mut last_import = None;
    let mut imports_end = None;
    let mut other_start = None;
    for item in items {
        if item.kind != ItemKind::Import {
            other_start = Some(u32::from(item.range.start()) as usize);
            break;
        }
        last_import = Some(item.range);
        imports_end = Some(end_of_line(text, u32::from(item.range.end()) as usize));
    }
    let offset = match (imports_end, other_start) {
        (Some(imports_end), Some(other_start)) => imports_end.min(other_start),
        (Some(imports_end), None) => imports_end,
        (None, Some(other_start)) => other_start,
        (None, None) => text.len(),
    };
    (offset.max(shebang_end(text)), last_import)
}

/// The offset directly after a shebang line, or 0 when the file has none.
pub fn shebang_end(text: &str) -> usize {
    if !text.starts_with("#!") {
        return 0;
    }
    text.find('\n').map_or(text.len(), |at| at + 1)
}

/// The offset directly after the next line break at or after `offset`; the
/// text end when the line is the last one.
fn end_of_line(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text.get(offset..)
        .and_then(|tail| tail.find('\n'))
        .map_or(text.len(), |at| offset + at + 1)
}

/// The file's own import style, read from its last leading import: the quote
/// character the specifiers use, whether a clause ends with a semicolon, and
/// the line ending the file uses. Files with no readable import clause fall back
/// to the ArkTS default (`'...';` and LF).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportStyle {
    pub quote: char,
    pub semicolon: bool,
    pub newline: &'static str,
}

impl ImportStyle {
    pub const DEFAULT: ImportStyle = ImportStyle {
        quote: '\'',
        semicolon: true,
        newline: "\n",
    };

    /// The style of `text`, witnessed by the leading import whose span is
    /// `last_import`.
    pub fn of(text: &str, last_import: Option<TextRange>) -> ImportStyle {
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let Some(slice) = last_import.and_then(|range| {
            let start = u32::from(range.start()) as usize;
            let end = u32::from(range.end()) as usize;
            text.get(start..end)
        }) else {
            return ImportStyle {
                newline,
                ..ImportStyle::DEFAULT
            };
        };
        ImportStyle {
            quote: if slice.contains('\'') {
                '\''
            } else if slice.contains('"') {
                '"'
            } else {
                ImportStyle::DEFAULT.quote
            },
            semicolon: slice.trim_end().ends_with(';'),
            newline,
        }
    }
}

/// One import clause as it will be inserted: `name`, `name as alias`, or the
/// default binding, wrapped in the clause form the request asks for.
pub fn import_line(entry: &str, request: &ImportRequest, style: &ImportStyle) -> String {
    let quote = style.quote;
    let clause = match request.form {
        ImportForm::Default | ImportForm::TypeOnlyDefault => entry.to_string(),
        ImportForm::Namespace => format!("* as {entry}"),
        ImportForm::Named | ImportForm::TypeOnlyNamed => format!("{{ {entry} }}"),
    };
    let type_modifier = if request.form.is_type_only() {
        "type "
    } else {
        ""
    };
    let semicolon = if style.semicolon { ";" } else { "" };
    format!(
        "import {type_modifier}{clause} from {quote}{}{quote}{semicolon}",
        request.specifier
    )
}

/// The text inserted at `offset`: a fresh line, breaking the current line first
/// when the insertion point is not already at a line start, using the file's own
/// line ending.
pub fn insertion_text(text: &str, offset: usize, line: &str) -> String {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    insertion_text_with_newline(text, offset, line, newline)
}

fn insertion_text_with_newline(text: &str, offset: usize, line: &str, newline: &str) -> String {
    let mut inserted = String::new();
    if offset > 0 && !text.get(..offset).is_some_and(|head| head.ends_with('\n')) {
        inserted.push_str(newline);
    }
    inserted.push_str(line);
    inserted.push_str(newline);
    inserted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse_with_config};

    fn outline(text: &str) -> (Vec<Item>, ItemTree) {
        let parsed = parse_with_config(text, ParseConfig::arkts());
        (parsed.module.items.clone(), ItemTree::lower(&parsed))
    }

    fn taken(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn apply(text: &str, edits: &[PlannedEdit]) -> String {
        let mut ordered: Vec<&PlannedEdit> = edits.iter().collect();
        ordered.sort_by_key(|edit| std::cmp::Reverse(u32::from(edit.range.start())));
        let mut out = text.to_string();
        for edit in ordered {
            let start = u32::from(edit.range.start()) as usize;
            let end = u32::from(edit.range.end()) as usize;
            out.replace_range(start..end, &edit.new_text);
        }
        out
    }

    #[test]
    fn a_candidate_batch_reuses_one_insertion_context_without_accumulating_edits() {
        for (text, prefix) in [
            ("const π = 1;\n", "import { NAME } from './other';\n"),
            (
                "import { a } from \"./a\"\r\nconst π = 1;\r\n",
                "import { NAME } from \"./other\"\r\n",
            ),
            (
                "#!/bin/arkts\nconst π = 1;",
                "import { NAME } from './other';\n",
            ),
        ] {
            let (items, tree) = outline(text);
            let bound = taken(&["a", "π"]);
            let context = ImportEditContext::new(text, &items, &tree, &bound);
            assert!(context.insertion.get().is_none());
            for index in 0..128 {
                let name = format!("Candidate{index}");
                let result = context.plan(&ImportRequest::named("./other", &name));
                assert_eq!(result.result, ImportEditResult::Added);
                assert_eq!(result.edits.len(), 1);
                assert_eq!(result.edits[0].new_text, prefix.replace("NAME", &name));
                assert_eq!(result.local_name, name);
                assert!(context.insertion.get().is_some());
                let applied = apply(text, &result.edits);
                assert_eq!(
                    applied.matches("from './other'").count()
                        + applied.matches("from \"./other\"").count(),
                    1
                );
            }
        }
    }

    #[test]
    fn existing_imports_and_refusals_do_not_prepare_insertion_style() {
        let text = "import { a } from './m';\n";
        let (items, tree) = outline(text);
        let bound = taken(&["a"]);
        let context = ImportEditContext::new(text, &items, &tree, &bound);
        assert_eq!(
            context.plan(&ImportRequest::named("./m", "a")).result,
            ImportEditResult::AlreadyImported { local: "a".into() }
        );
        assert_eq!(
            context.plan(&ImportRequest::named("./m", "b")).result,
            ImportEditResult::Merged
        );
        assert!(context.insertion.get().is_none());
        let blocked: HashSet<String> = std::iter::once("B".to_owned())
            .chain((1..=MAX_ALIAS_ATTEMPTS).map(|n| format!("B_{n}")))
            .collect();
        let refused = ImportEditContext::new(text, &items, &tree, &blocked);
        assert_eq!(
            refused.plan(&ImportRequest::named("./other", "B")).result,
            ImportEditResult::LocalConflict { local: "B".into() }
        );
        assert!(refused.insertion.get().is_none());
    }

    #[test]
    fn a_new_named_import_is_inserted_after_the_import_block() {
        let text = "import { a } from './a';\nconst x = 1;\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./b", "helper"),
            &taken(&[]),
        );
        assert_eq!(outcome.result, ImportEditResult::Added);
        assert!(!outcome.aliased);
        assert_eq!(
            apply(text, &outcome.edits),
            "import { a } from './a';\nimport { helper } from './b';\nconst x = 1;\n"
        );
    }

    #[test]
    fn a_named_import_merges_into_the_same_specifier() {
        let text = "import { a } from './m';\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./m", "b"),
            &taken(&["a"]),
        );
        assert_eq!(outcome.result, ImportEditResult::Merged);
        assert_eq!(apply(text, &outcome.edits), "import { a, b } from './m';\n");
    }

    #[test]
    fn a_named_import_merges_into_an_empty_clause() {
        let text = "import {} from './m';\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./m", "b"),
            &taken(&[]),
        );
        assert_eq!(outcome.result, ImportEditResult::Merged);
        assert_eq!(apply(text, &outcome.edits), "import { b } from './m';\n");
    }

    #[test]
    fn a_named_import_joins_a_default_clause_beside_its_default() {
        let text = "import Card from './card';\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./card", "CardModel"),
            &taken(&["Card"]),
        );
        assert_eq!(outcome.result, ImportEditResult::Merged);
        assert_eq!(
            apply(text, &outcome.edits),
            "import Card, { CardModel } from './card';\n"
        );
    }

    #[test]
    fn a_default_import_joins_a_named_clause() {
        let text = "import { a } from './m';\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::default("./m", "D"),
            &taken(&["a"]),
        );
        assert_eq!(outcome.result, ImportEditResult::Merged);
        assert_eq!(apply(text, &outcome.edits), "import D, { a } from './m';\n");
    }

    #[test]
    fn an_already_imported_exported_name_is_not_imported_twice() {
        let text = "import { a as b } from './m';\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./m", "a"),
            &taken(&["b"]),
        );
        assert_eq!(
            outcome.result,
            ImportEditResult::AlreadyImported {
                local: "b".to_string()
            }
        );
        assert!(outcome.edits.is_empty());
    }

    #[test]
    fn a_local_collision_takes_a_legal_alias() {
        let text = "const b = 1;\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./m", "b"),
            &taken(&["b"]),
        );
        assert_eq!(outcome.result, ImportEditResult::Added);
        assert!(outcome.aliased);
        assert_eq!(outcome.local_name, "b_1");
        assert_eq!(
            apply(text, &outcome.edits),
            "import { b as b_1 } from './m';\nconst b = 1;\n"
        );
    }

    #[test]
    fn a_type_only_import_is_not_merged_into_a_value_clause() {
        let text = "import { a } from './m';\n";
        let (items, tree) = outline(text);
        let mut request = ImportRequest::named("./m", "T");
        request.form = ImportForm::TypeOnlyNamed;
        let outcome = import_edit(text, &items, &tree, &request, &taken(&["a"]));
        assert_eq!(outcome.result, ImportEditResult::Added);
        assert_eq!(
            apply(text, &outcome.edits),
            "import { a } from './m';\nimport type { T } from './m';\n"
        );
    }

    #[test]
    fn the_files_own_quote_semicolon_and_line_ending_are_kept() {
        let text = "#!/usr/bin/env arkts\r\nimport { a } from \"./a\"\r\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./b", "helper"),
            &taken(&[]),
        );
        assert_eq!(
            apply(text, &outcome.edits),
            "#!/usr/bin/env arkts\r\nimport { a } from \"./a\"\r\nimport { helper } from \"./b\"\r\n"
        );
    }

    #[test]
    fn a_shebang_and_leading_comment_keep_their_lines() {
        let text = "#!/usr/bin/env arkts\n// leading comment\nconst x = 1;\n";
        let (items, tree) = outline(text);
        let outcome = import_edit(
            text,
            &items,
            &tree,
            &ImportRequest::named("./b", "helper"),
            &taken(&[]),
        );
        let text = apply(text, &outcome.edits);
        assert!(
            text.starts_with("#!/usr/bin/env arkts\n// leading comment\n"),
            "got {text:?}"
        );
        assert!(text.contains("import { helper } from './b';\nconst x = 1;"));
    }
}
