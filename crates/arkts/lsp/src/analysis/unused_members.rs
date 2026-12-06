use std::collections::BTreeMap;

use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode, Severity};
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::syntax_role::{for_each_member_reference, is_write_only_target};
use crate::syntax::ast::{Item, ItemKind, Module};
use crate::syntax::green::GreenNode;
use crate::text::TextRange;

struct PrivateMember<'a> {
    name: &'a str,
    name_range: TextRange,
    owner_range: TextRange,
}

pub(super) fn diagnostics(green: &GreenNode, module: &Module, text: &str) -> Vec<Diagnostic> {
    let mut members = Vec::new();
    for item in &module.items {
        collect_members(item, text, None, &mut members);
    }
    let mut unread: BTreeMap<_, _> = members
        .into_iter()
        .map(|member| ((member.name_range.start(), member.name_range.end()), member))
        .collect();
    if unread.is_empty() {
        return Vec::new();
    }
    let namespaces = NamespaceIndex::build(green);
    for_each_member_reference(green, &namespaces, |name, range| {
        if is_write_only_target(green, range) {
            return;
        }
        let matched: Vec<_> = unread
            .iter()
            .filter(|(_, member)| member.name == name && member.owner_range.contains(range.start()))
            .map(|(key, _)| *key)
            .collect();
        for key in matched {
            unread.remove(&key);
        }
    });
    unread
        .into_values()
        .map(|member| {
            Diagnostic::new(
                DiagnosticCode::DeclarationUnusedMember,
                Severity::Warning,
                member.name_range,
                format!("'{}' is declared but its value is never read.", member.name),
            )
        })
        .collect()
}

fn collect_members<'a>(
    item: &'a Item,
    text: &str,
    owner: Option<&'a Item>,
    out: &mut Vec<PrivateMember<'a>>,
) {
    let owner = matches!(item.kind, ItemKind::Class | ItemKind::Struct)
        .then_some(item)
        .or(owner);
    if let Some(owner) = owner
        && let (Some(name), Some(name_range)) = (item.name.as_deref(), item.name_range)
        && item.decorators.is_empty()
        && private_modifier(text, item.range, name_range)
    {
        out.push(PrivateMember {
            name,
            name_range,
            owner_range: owner.body_range.unwrap_or(owner.range),
        });
    }
    for member in &item.members {
        collect_members(member, text, owner, out);
    }
}

fn private_modifier(text: &str, range: TextRange, name_range: TextRange) -> bool {
    let start = u32::from(range.start()) as usize;
    let end = u32::from(name_range.start()) as usize;
    text.get(start..end)
        .is_some_and(|prefix| prefix.split_whitespace().any(|word| word == "private"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostics(source: &str) -> Vec<Diagnostic> {
        let parsed = crate::syntax::parse(source);
        super::diagnostics(&parsed.green, &parsed.module, source)
    }

    #[test]
    fn reports_a_private_member_that_is_only_written() {
        let source = "class Page { private scrollY: number = 0; move() { this.scrollY = 1; } }";
        let found = diagnostics(source);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].code, DiagnosticCode::DeclarationUnusedMember);
        assert_eq!(
            found[0].message,
            "'scrollY' is declared but its value is never read."
        );
    }

    #[test]
    fn a_read_compound_write_decorator_and_public_member_are_not_reported() {
        let source = "class Page {
            private read: number = 0;
            private compound: number = 0;
            @State public visible: number = 0;
            move() { print(this.read); this.compound += 1; }
        }";
        assert!(diagnostics(source).is_empty());
    }

    #[test]
    fn same_named_private_members_keep_their_own_owners() {
        let source = "class First { private value: number = 0; }
        class Second { private value: number = 0; read() { print(this.value); } }";
        let found = diagnostics(source);
        assert_eq!(found.len(), 1);
        assert!(found[0].message.contains("'value'"));
    }
}
