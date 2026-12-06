//! `init-list-component` (reference `etsLint` id `invalidInitOfList`): a `List`
//! component written in a `build()` or `@Builder`/`@LocalBuilder` body must
//! initialize both its width and its height.
//!
//! The rule mirrors DevEco 26.0.0.851's `ace-server` rule of the same name.
//! The reference anchors the component callee (`List`) and treats an
//! attribute chain as initialized when it carries `.width(...)` **and**
//! `.height(...)`, or a `.size({ width, height })` whose argument is an object
//! literal (or an identifier the type checker sees initialized by one). It
//! also follows the chain's extension calls: a name matching a file-scope
//! `@Extend(List)`/`@Styles` function or an `@Styles` method of the enclosing
//! struct counts when that function's body initializes width and height.
//! `@AnimatableExtend` is deliberately **not** followed: the reference's chain
//! walk accepts only `@Extend(Component)`, so treating an animatable extension
//! as initialization would hide a reference report.
//! Because both dimensions are required, `List() { … }.width('100%')` is
//! reported — the message says "width **and** height".
//!
//! This module reads the component chain, declarations and extension
//! definitions from [`ArkUiHir`]; it adds no second parse and no type system.
//! A `.size(id)` argument is resolved through the file's binder scope to the
//! declaration the occurrence binds, so a parameter or local shadowing a
//! same-named file constant is read exactly as the reference's type checker
//! reads it; the resolved declaration's initializer must be a literal object.
//! Initializers this file cannot prove — an imported constant, a computed
//! value, an unbound ambient name — do not count as initialization (the
//! reference also recognizes only a declaration initializer that is an object
//! literal, so this is the same fail direction, with imports as the one
//! recorded divergence direction).

use crate::analysis::arkui::{
    ArkUiHir, BuilderDef, ComponentCall, ComponentDeclKind, ComponentMemberKind, ExtendDef,
    StylesDef,
};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::scope::{Scope, lookup_symbol};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::symbol::{Namespace, Symbol, SymbolKind};
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::kind::SyntaxKind;
use crate::syntax::{ParseConfig, ParseOutput};
use crate::text::{TextPosition, TextRange};

/// The reference message (`invalidInitOfList`), verbatim.
const MESSAGE: &str =
    "You are advised to initialize the width and height attributes of the List component.";

/// Which of the two required dimensions was initialized so far.
#[derive(Clone, Copy, Default)]
struct Initialization {
    width: bool,
    height: bool,
}

impl Initialization {
    const fn complete(self) -> bool {
        self.width && self.height
    }

    fn absorb(&mut self, (width, height): (bool, bool)) {
        self.width |= width;
        self.height |= height;
    }
}

/// Every `invalidInitOfList` diagnostic for one parsed file.
///
/// The caller owns the language-mode gate: this entry returns nothing for a
/// parse the ArkUI HIR does not lower (a non-ArkUI document), and the pipeline
/// runs it only for ArkTS sources carrying the ArkUI DSL syntax feature.
///
/// `bindings` is the file's binder scope (the declaration stage's scope, the
/// same one unused-import and name-resolution rules read). A `.size(id)`
/// argument is resolved through it to the declaration the `id` occurrence
/// binds, so a parameter/local shadowing a same-named file constant is read as
/// the reference's type checker reads it. Without a scope the rule stays
/// fail-closed: only a literal object argument counts.
pub fn diagnostics(
    snapshot: &AnalysisSnapshot,
    parsed: &ParseOutput,
    config: ParseConfig,
    bindings: Option<&Scope>,
) -> Vec<Diagnostic> {
    let hir = snapshot.arkui_hir_of_output(parsed, config);
    diagnostics_from_hir(&hir, parsed, bindings)
}

pub(crate) fn diagnostics_from_hir(
    hir: &ArkUiHir,
    parsed: &ParseOutput,
    bindings: Option<&Scope>,
) -> Vec<Diagnostic> {
    let source = parsed.green.text();
    let mut out = Vec::new();
    for component in &hir.components {
        if component.name != "List" || !inside_build_context(hir, component.range) {
            continue;
        }
        let mut initialization = Initialization::default();
        direct_attributes(component, parsed, &source, bindings, &mut initialization);
        if !initialization.complete() {
            extension_chain(
                hir,
                component,
                &source,
                parsed,
                bindings,
                &mut initialization,
            );
        }
        if initialization.complete() {
            continue;
        }
        out.push(Diagnostic::new(
            DiagnosticCode::ArkUiInvalidInitOfList,
            Severity::Warning,
            component.name_range,
            MESSAGE,
        ));
    }
    out
}

/// Whether `range` is written inside a `build()` method of a `struct`, a
/// `@Builder` method, or a `@Builder`/`@LocalBuilder` function.
///
/// The reference's `insideBuildMethodDeclaration`: it asks whether *any*
/// ancestor is a builder function or a `build` method of a struct, so range
/// containment is the exact question. A `build` method of a `class` is not a
/// struct build method and does not count.
fn inside_build_context(hir: &ArkUiHir, range: TextRange) -> bool {
    if hir
        .builder_defs
        .iter()
        .any(|def: &BuilderDef| contains(def.range, range))
    {
        return true;
    }
    hir.metadata.iter().any(|metadata| {
        metadata.kind == ComponentDeclKind::Struct
            && metadata.members.iter().any(|member| {
                member.kind == ComponentMemberKind::Method
                    && member.name.as_deref() == Some("build")
                    && contains(member.range, range)
            })
    })
}

/// Read `.width`, `.height` and `.size(...)` off the component's own chain.
fn direct_attributes(
    component: &ComponentCall,
    parsed: &ParseOutput,
    source: &str,
    bindings: Option<&Scope>,
    initialization: &mut Initialization,
) {
    for attribute in &component.attributes {
        match attribute.name.as_str() {
            "width" => initialization.width = true,
            "height" => initialization.height = true,
            "size" => {
                if let Some(argument) = attribute.args.first() {
                    initialization.absorb(size_dimensions(
                        argument.text.trim(),
                        argument.range.start(),
                        parsed,
                        source,
                        bindings,
                    ));
                }
            }
            _ => {}
        }
    }
}

/// The dimensions a `.size(argument)` initializes: a literal object argument,
/// or an identifier resolved through the file's binder to a declaration whose
/// initializer is one.
fn size_dimensions(
    argument: &str,
    position: TextPosition,
    parsed: &ParseOutput,
    source: &str,
    bindings: Option<&Scope>,
) -> (bool, bool) {
    if argument.starts_with('{') {
        return object_properties(argument);
    }
    if !is_identifier(argument) {
        return (false, false);
    }
    let Some(symbol) =
        bindings.and_then(|scope| lookup_symbol(scope, position, argument, Namespace::Value))
    else {
        // An unbound name (an import, an ambient global, or a detached file
        // without a binder scope) is not an initialization this file can prove.
        return (false, false);
    };
    declaration_initialization(parsed, source, symbol)
}

/// The dimensions a resolved declaration's own initializer proves.
///
/// Only const/let/var/field declarations carry an initializer this rule can
/// read; a parameter or an import resolves the name but proves no object
/// literal. The declaration's exact source slice is tried first; when the
/// binder's symbol span is the name token only, the smallest variable/field
/// CST node covering it supplies the declaration text.
fn declaration_initialization(parsed: &ParseOutput, source: &str, symbol: &Symbol) -> (bool, bool) {
    if !matches!(
        symbol.kind,
        SymbolKind::Const | SymbolKind::Let | SymbolKind::Var | SymbolKind::Field
    ) {
        return (false, false);
    }
    if let Some(slice) = source.get(range_usize(symbol.range))
        && let Some(initializer) = declaration_object_literal(slice, &symbol.name)
    {
        return object_properties(initializer);
    }
    let Some(declaration) = declaration_node_text(parsed, symbol) else {
        return (false, false);
    };
    declaration_object_literal(&declaration, &symbol.name)
        .map(object_properties)
        .unwrap_or((false, false))
}

/// The text of the smallest variable/field CST node covering the symbol's name
/// token, for binders whose symbol span does not include the initializer.
fn declaration_node_text(parsed: &ParseOutput, symbol: &Symbol) -> Option<String> {
    let anchor = symbol.name_range.start();
    let mut stack: Vec<(GreenNode, TextPosition)> =
        vec![(parsed.green.clone(), TextPosition::from(0))];
    let mut best: Option<GreenNode> = None;
    let mut best_len = u32::MAX;
    while let Some((node, start)) = stack.pop() {
        let range = TextRange::new(start, start + node.text_len());
        if matches!(
            node.kind(),
            SyntaxKind::VariableDeclaration | SyntaxKind::FieldDeclaration
        ) && range.start() <= anchor
            && anchor < range.end()
            && u32::from(range.end()) - u32::from(range.start()) < best_len
        {
            best_len = u32::from(range.end()) - u32::from(range.start());
            best = Some(node.clone());
        }
        let mut offset = start;
        let mut children = Vec::new();
        for child in node.children() {
            let child_range = TextRange::new(offset, offset + child.text_len());
            offset = child_range.end();
            children.push((child, child_range));
        }
        for (child, child_range) in children.into_iter().rev() {
            if let GreenElement::Node(child) = child {
                stack.push((child, child_range.start()));
            }
        }
    }
    best.map(|node| node.text())
}

/// Follow `.ext()` links on the component chain into `@Extend(List)` and
/// `@Styles` bodies. The reference checks the file-scope functions first, then
/// the enclosing struct's `@Styles` methods whose names the file-scope set does
/// not already carry. `@AnimatableExtend` is deliberately **not** a source: the
/// reference's `b()` only accepts `@Extend(Component)` declarations, and
/// following `@AnimatableExtend(List)` here would hide reports the reference
/// makes.
fn extension_chain(
    hir: &ArkUiHir,
    component: &ComponentCall,
    source: &str,
    parsed: &ParseOutput,
    bindings: Option<&Scope>,
    initialization: &mut Initialization,
) {
    let mut global: Vec<(&str, TextRange)> = hir
        .extend_defs
        .iter()
        .filter(|def: &&ExtendDef| is_extend_list(def))
        .filter_map(|def| def.name.as_deref().map(|name| (name, def.range)))
        .chain(
            hir.styles_defs
                .iter()
                .filter(|def: &&StylesDef| def.owner.is_none())
                .filter_map(|def| def.name.as_deref().map(|name| (name, def.range))),
        )
        .collect();
    global.sort_by_key(|(_, range)| range.start());
    let global_names: Vec<&str> = global.iter().map(|(name, _)| *name).collect();
    let struct_name = enclosing_struct(hir, component.range);
    let local: Vec<(&str, TextRange)> = hir
        .styles_defs
        .iter()
        .filter(|def| {
            def.owner.is_some()
                && struct_name
                    .as_deref()
                    .is_some_and(|name| def.owner.as_deref() == Some(name))
                && def
                    .name
                    .as_deref()
                    .is_some_and(|name| !global_names.contains(&name))
        })
        .filter_map(|def| def.name.as_deref().map(|name| (name, def.range)))
        .collect();
    for attribute in &component.attributes {
        for (name, range) in &global {
            if *name != attribute.name {
                continue;
            }
            if let Some((base, body)) = body_slice(source, *range) {
                initialization.absorb(chain_initialization(body, base, parsed, source, bindings));
            }
            if initialization.complete() {
                return;
            }
        }
        for (name, range) in &local {
            if *name != attribute.name {
                continue;
            }
            if let Some((base, body)) = body_slice(source, *range) {
                initialization.absorb(chain_initialization(body, base, parsed, source, bindings));
            }
            if initialization.complete() {
                return;
            }
        }
    }
}

/// Whether the definition is the reference's `@Extend(List)` — not
/// `@AnimatableExtend(List)`, which the reference does not follow.
fn is_extend_list(def: &ExtendDef) -> bool {
    def.decorator.name == "Extend" && def.component.as_deref() == Some("List")
}

/// The body text of a declaration's own range (the last brace pair) and the
/// byte position that text starts at.
fn body_slice(source: &str, range: TextRange) -> Option<(TextPosition, &str)> {
    let body = body_range(source, range)?;
    let text = source.get(range_usize(body))?;
    Some((body.start(), text))
}

/// The attribute chain written in one extension body: `.width(...)`,
/// `.height(...)` and `.size(...)` names, in source order, outside strings,
/// comments and templates.
fn chain_initialization(
    body: &str,
    base: TextPosition,
    parsed: &ParseOutput,
    source: &str,
    bindings: Option<&Scope>,
) -> (bool, bool) {
    attribute_names(body, base, parsed, source, bindings)
}

/// Scan a source slice for `.name` links and `.size(...)` arguments, returning
/// the dimensions they initialize. `base` is the slice's absolute position, so
/// a `.size(id)` argument is resolved through the binder at its real offset.
fn attribute_names(
    slice: &str,
    base: TextPosition,
    parsed: &ParseOutput,
    source: &str,
    bindings: Option<&Scope>,
) -> (bool, bool) {
    let bytes = slice.as_bytes();
    let mut width = false;
    let mut height = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_string(bytes, i, bytes[i]),
            b'`' => i = skip_template(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => i = skip_line_comment(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'*') => i = skip_block_comment(bytes, i),
            b'.' => {
                let mut start = i + 1;
                while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                    start += 1;
                }
                if start < bytes.len() && is_ident_start(bytes[start]) {
                    let mut end = start + 1;
                    while end < bytes.len() && is_ident_continue(bytes[end]) {
                        end += 1;
                    }
                    let name = &slice[start..end];
                    match name {
                        "width" => width = true,
                        "height" => height = true,
                        "size" => {
                            if let Some(open) = call_open_paren(bytes, end)
                                && let Some(close) = matching_paren_end(bytes, open)
                            {
                                let inner = &slice[open + 1..close];
                                let trimmed = inner.trim();
                                let leading = inner.len() - inner.trim_start().len();
                                let argument_start = TextPosition::from(
                                    u32::from(base) + open as u32 + 1 + leading as u32,
                                );
                                let (w, h) = size_dimensions(
                                    trimmed,
                                    argument_start,
                                    parsed,
                                    source,
                                    bindings,
                                );
                                width |= w;
                                height |= h;
                            }
                        }
                        _ => {}
                    }
                    i = end;
                    continue;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    (width, height)
}

/// The `(` of a call whose callee ends at `after`, when the next significant
/// byte is one.
fn call_open_paren(bytes: &[u8], mut after: usize) -> Option<usize> {
    while after < bytes.len() && bytes[after].is_ascii_whitespace() {
        after += 1;
    }
    (bytes.get(after) == Some(&b'(')).then_some(after)
}

/// The byte offset just past the `)` matching the `(` at `open`, honoring
/// nested brackets and strings.
fn matching_paren_end(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string(bytes, i, bytes[i]);
                continue;
            }
            b'`' => {
                i = skip_template(bytes, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The top-level `width`/`height` member names of one object literal.
///
/// The reference reads `prop.name` of the argument object literal, so a
/// shorthand member (`{ width, height }`) and a member method (`{ width() {} }`)
/// count too, while a nested object's members and value identifiers do not.
fn object_properties(text: &str) -> (bool, bool) {
    let bytes = text.as_bytes();
    let mut width = false;
    let mut height = false;
    let mut depth = 0i32;
    let mut expect_member = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string(bytes, i, bytes[i]);
                continue;
            }
            b'`' => {
                i = skip_template(bytes, i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = skip_line_comment(bytes, i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_block_comment(bytes, i);
                continue;
            }
            b'{' => {
                depth += 1;
                expect_member = depth == 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth <= 0 {
                    break;
                }
                i += 1;
            }
            b',' if depth == 1 => {
                expect_member = true;
                i += 1;
            }
            b'.' if depth == 1 && bytes.get(i + 1) == Some(&b'.') => {
                // A spread member has no property name; skip the spread's
                // expression as ordinary value bytes.
                expect_member = false;
                i += 2;
            }
            byte if is_ident_start(byte) => {
                let start = i;
                i += 1;
                while i < bytes.len() && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                if depth == 1 && expect_member {
                    match &text[start..i] {
                        "width" => width = true,
                        "height" => height = true,
                        _ => {}
                    }
                }
                expect_member = false;
            }
            _ => i += 1,
        }
    }
    (width, height)
}

/// The object-literal initializer of a declaration whose binding is `name`.
fn declaration_object_literal<'s>(text: &'s str, name: &str) -> Option<&'s str> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string(bytes, i, bytes[i]);
                continue;
            }
            b'`' => {
                i = skip_template(bytes, i);
                continue;
            }
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b'=' if depth == 0 && bytes.get(i + 1) != Some(&b'=') => {
                let binding = &text[..i];
                let names = binding.split(|character: char| {
                    !character.is_alphanumeric() && character != '_' && character != '$'
                });
                if names.into_iter().any(|token| token == name) {
                    let initializer = text[i + 1..].trim_start();
                    return initializer.starts_with('{').then_some(initializer);
                }
                return None;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_identifier(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && is_ident_start(bytes[0])
        && bytes[1..].iter().all(|byte| is_ident_continue(*byte))
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn skip_string(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    i += 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            byte if byte == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn skip_template(bytes: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'`' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn skip_line_comment(bytes: &[u8], i: usize) -> usize {
    bytes[i..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map(|offset| i + offset + 1)
        .unwrap_or(bytes.len())
}

fn skip_block_comment(bytes: &[u8], i: usize) -> usize {
    let mut j = i + 2;
    while j < bytes.len() {
        if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
            return j + 2;
        }
        j += 1;
    }
    bytes.len()
}

fn contains(outer: TextRange, inner: TextRange) -> bool {
    outer.start() <= inner.start() && inner.end() <= outer.end()
}

/// The body span of a declaration: the last brace pair of its own range.
fn body_range(source: &str, range: TextRange) -> Option<TextRange> {
    let text = source.get(range_usize(range))?;
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut body_open = None;
    for index in (0..bytes.len()).rev() {
        match bytes[index] {
            b'}' => depth += 1,
            b'{' => {
                depth -= 1;
                if depth == 0 {
                    body_open = Some(index);
                    break;
                }
            }
            _ => {}
        }
    }
    let open = body_open?;
    let start = u32::from(range.start()) + open as u32;
    Some(TextRange::new(TextPosition::from(start), range.end()))
}

fn range_usize(range: TextRange) -> std::ops::Range<usize> {
    (u32::from(range.start()) as usize)..(u32::from(range.end()) as usize)
}

/// The enclosing `struct` name of `range`, when the component is written in one.
fn enclosing_struct(hir: &ArkUiHir, range: TextRange) -> Option<String> {
    hir.metadata
        .iter()
        .filter(|metadata| {
            metadata.kind == ComponentDeclKind::Struct && contains(metadata.range, range)
        })
        .min_by_key(|metadata| u32::from(metadata.range.end()) - u32::from(metadata.range.start()))
        .and_then(|metadata| metadata.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse};

    fn diagnostics_for(source: &str) -> Vec<Diagnostic> {
        let parsed = parse(source);
        let hir = ArkUiHir::lower(&parsed, ParseConfig::arkts());
        diagnostics_from_hir(&hir, &parsed, None)
    }

    #[test]
    fn object_properties_accepts_literal_shorthand_and_rejects_value_identifiers() {
        assert_eq!(object_properties("{ width: 1, height: 2 }"), (true, true));
        assert_eq!(object_properties("{ width, height }"), (true, true));
        assert_eq!(object_properties("{ width: 1 }"), (true, false));
        assert_eq!(object_properties("{ style: width }"), (false, false));
        assert_eq!(object_properties("{ inner: { width: 1 } }"), (false, false));
        assert_eq!(
            object_properties("{ width: 1, style: { height: 2 } }"),
            (true, false)
        );
    }

    #[test]
    fn a_list_in_a_build_method_without_dimensions_is_reported_on_the_callee() {
        let source = "@Component\nstruct Page { build() { List() { } } }";
        let diagnostics = diagnostics_for(source);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, DiagnosticCode::ArkUiInvalidInitOfList);
        let start = source.find("List").expect("the case writes the component") as u32;
        assert_eq!(
            diagnostics[0].range,
            TextRange::new(TextPosition::from(start), TextPosition::from(start + 4))
        );
        assert_eq!(diagnostics[0].message, MESSAGE);
    }
}
