//! The **object-literal** half of the receiver shape: whether a receiver is an
//! object literal (and which literal), whether a token is a property read at
//! all, and the **object-property symbol**'s shape readers.
//!
//! An object literal's key is not a member of a type body: these readers answer
//! a shape question rather than a member question, which is why they are
//! separate from the receiver verdicts ([`Navigation::access_receiver_is_object_literal`],
//! [`Navigation::expression_is_object_literal`],
//! [`Navigation::name_is_object_literal`],
//! [`Navigation::this_is_object_literal`]).
//!
//! [`Navigation::access_is_property_read`],
//! [`Navigation::lexical_token_is_property`] and
//! [`Navigation::lexical_identity_token_is_property`] are the lexical half of
//! the same question: whether a token of the declaring file is a property read
//! at all.
//!
//! The **object-property symbol** readers live here too
//! (`R0-OBJECT-PROPERTY-SYMBOL`):
//! [`Navigation::object_literal_group_for_receiver`] finds the literal value a
//! receiver proves, [`Navigation::object_literal_key`] finds one of its keys,
//! [`Navigation::object_property_spelling`] classifies a key, access, string key
//! or binding pattern key, and
//! [`Navigation::object_literal_declaration_property`] answers whether an
//! identity is such a key.
//!
//! A key whose literal has a **written context** of a type body is the member's
//! spelling rather than the literal's own property; that half —
//! the context readers and their alias walk — lives in
//! [`contextual`](super::contextual), and this module keeps the literal/key
//! shape readers it consumes.
//!
//! Depends on: [`model`](super::model), [`tokens`](super::tokens),
//! [`type_syntax`](super::type_syntax),
//! [`syntax_regions`](super::syntax_regions),
//! [`declaration_lookup`](super::declaration_lookup),
//! [`spelling`](super::spelling).

use super::{
    AnchorTarget, Navigation, ObjectProperty, ObjectPropertySpelling, PatternSource,
    containers::class_expression_body,
    spelling::{
        assignment_pattern_shorthand, destructured_key, destructured_shorthand_key,
        object_literal_property_name, string_key_range,
    },
    syntax_regions::declaration_initializer,
    tokens::{
        GROUP_DEPTH, enclosing_group, is_property_access, matching_group_end, matching_group_start,
        receiver_end, receiver_is_value_flow, token_text,
    },
    type_syntax::{ThisGroup, this_group},
};
use crate::analysis::module_graph::LoadedModule;
use crate::analysis::scope::binding_at;
use crate::analysis::symbol::Namespace;
use crate::syntax::{Token, TokenKind};
use crate::text::TextRange;
use std::sync::Arc;

impl<'a> Navigation<'a> {
    /// Whether the access `receiver.name` (the name token at `index`) provably
    /// reads a **property** of an object value rather than a lexical binding:
    /// the receiver is a construction of a type body of *any* file of the table,
    /// a type body's own name (its static side), `this` inside a type body or an
    /// object literal's member, an object literal, or a name whose own
    /// declaration proves one of those.
    ///
    /// A lexical (module-scope or scope-bound) identity has no member
    /// declaration project beyond this proof, so a token this answers `true`
    /// for is excluded from its occurrence set: `obj.route` with
    /// `const obj = { route: 1 }` and `new C().pick()` are other symbols'
    /// properties, never uses of a same-named binding
    /// (`R0-MEMBER-OCCURRENCE-SCOPE`).
    ///
    /// A receiver whose declaration writes a value type this layer cannot read
    /// answers `true` as well ([`Navigation::receiver_writes_an_unread_value_type`]):
    /// the access reads *that* type's member, never a same-named binding.
    pub(super) fn access_is_property_read(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        let Some(end) = receiver_end(index) else {
            return false;
        };
        // A **value-flow** receiver — a call result (`make().m`), a construction
        // (`new C().m`) or a member read of one (`h.box.m`). The property such an
        // access reads is declared by a type body, never by a lexical binding:
        // no scope of the file binds the *head* of a call result, so the token is
        // no lexical reference whether or not this layer can prove which body the
        // expression produces. Handing the unprovable ones to the lexical rule
        // let a same-named parameter claim the token and answer
        // `{parameter, access}` — a rename that rewrites the parameter and the
        // access while the member keeps its name, i.e. broken code.
        if receiver_is_value_flow(tokens, end) {
            return true;
        }
        // A property read whose receiver chain is **headed by `this`**
        // (`this.m`, `this.held.m`, `this.constructor.m`, and a nested plain
        // function's dynamic `this.m`): no scope of the file binds `this`, so
        // the name after the dot is a property of that receiver in every
        // reading and never a lexical reference. Handing an unplaceable one to
        // the lexical rule let a same-named binding claim a token no rename
        // owns — the stale-spelling half of
        // (`R0-MEMBER-THIS-STATIC-SCOPE`).
        if Self::receiver_chain_head_is_this(file, tokens, end) {
            return true;
        }
        // A local function value has no body members. Even when the requested
        // member is absent, the access is still a property read and must not
        // become a lexical reference to a same-named local binding.
        if self.receiver_initializer_is_callable(file, tokens, end) {
            return true;
        }
        if self.receiver_initializer_is_value(file, tokens, end) {
            return true;
        }
        // A **bare name of this file whose declaration writes a value type** this
        // layer could not read (`b: Box[]`, `b: Array<Box>`, `b: unknown.Box`,
        // `b: Missing`, `b: A | B`): the type the writer spelled is the value's
        // type, so the access reads a member of *that* type and its name is no
        // lexical reference of the file. A same-named module binding must not
        // claim it — the reference answers `NO_RENAME_INFO` here (`TS2339`), and
        // rewriting the module function while leaving the access stale is the
        // partial edit this arm exists to refuse
        // (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`).
        if self.receiver_writes_an_unread_value_type(file, tokens, end) {
            return true;
        }
        self.expression_is_object_value(file, tokens, end, 0)
    }

    /// Whether the **lexical** token at `index` is a property spelling rather
    /// than a lexical reference: an object literal's property name, or a
    /// `receiver.name` whose receiver provably names an object value. The one
    /// predicate every lexical occurrence scan shares
    /// ([`Self::scan_file`], [`Self::binding_uses`], [`Self::binding_occurrences`]),
    /// so a module-level symbol and an import binding agree about which tokens
    /// are not theirs.
    pub(super) fn lexical_token_is_property(
        &self,
        tokens: &[Token],
        index: usize,
        file: &Arc<LoadedModule>,
        name: &str,
    ) -> bool {
        if object_literal_property_name(file, tokens, index, name) {
            return true;
        }
        is_property_access(tokens, index) && self.access_is_property_read(file, tokens, index)
    }

    /// The two exclusions of [`Self::lexical_token_is_property`], decided
    /// separately because they are not the same kind of proof.
    ///
    /// An object literal's **property name** is no reference in any direction:
    /// it is excluded from a lexical identity's set and from a member's alike
    /// ([`object_literal_property_name`]).
    ///
    /// A provable **property read** (`new C().pick()`, `obj.route` with
    /// `const obj = { route: 1 }`) is another symbol's property, so it is no use
    /// of a **lexical** identity — but for a type-body **member** it is exactly
    /// the shape this layer cannot always decide: the receiver may be a subtype
    /// that inherits the member, and the declaring file's historical fallback
    /// answers such an access through the file's token rule
    /// (`Undecided::Lexical`). Excluding it there would be a silent miss; the
    /// member direction keeps the fallback, and the fail-closed side of the
    /// proof is [`Self::member_uses_in_other_files`]'s ([`Undecided::Refuse`]).
    pub(super) fn lexical_identity_token_is_property(
        &self,
        tokens: &[Token],
        index: usize,
        file: &Arc<LoadedModule>,
        name: &str,
    ) -> bool {
        object_literal_property_name(file, tokens, index, name)
            || (is_property_access(tokens, index)
                && self.access_is_property_read(file, tokens, index))
    }

    /// Whether the receiver of the access whose name token is at `index` is
    /// provably an **object literal** value: a `{ … }` in expression position,
    /// an object literal's own method's `this`, or a name whose declaration is
    /// initialized with one (`const other = { run: 1 }`, through one further
    /// declarator at most).
    ///
    /// Narrower than [`Self::access_is_property_read`] on purpose: a *type
    /// body* receiver may be a subtype this model cannot see through
    /// (`class Sub extends Box {}` + `new Sub().run()`), and there the member's
    /// declaring file keeps its historical lexical rule. An object literal is no
    /// type body at all, so nothing can inherit the member through it
    /// ([`Receiver::Unprovable`] + this proof ⇒ [`MemberSpelling::Excluded`]).
    pub(super) fn access_receiver_is_object_literal(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        let Some(end) = receiver_end(index) else {
            return false;
        };
        self.expression_is_object_literal(file, tokens, end, 0)
    }

    /// Whether the expression ending at `end` provably produces an object
    /// literal (see [`Self::access_receiver_is_object_literal`]).
    fn expression_is_object_literal(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> bool {
        let text = file.document.text();
        match tokens.get(end).map(|token| token.kind) {
            // A class expression also ends at `}`, but it is a type body, not a
            // literal: the receiver proof reads it as one.
            Some(TokenKind::RBrace) => {
                class_expression_body(file, tokens[end].range.end()).is_none()
            }
            Some(TokenKind::Ident) => {
                let written = token_text(text, tokens[end].range);
                match crate::analysis::arkui::is_this_receiver(written) {
                    true => self.this_is_object_literal(file, tokens, end),
                    false => self.name_is_object_literal(file, tokens, end, written, depth),
                }
            }
            _ => false,
        }
    }

    /// Whether the name at `index` is declared with an object literal: the
    /// declarator's initializer is one.
    fn name_is_object_literal(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        written: &str,
        depth: usize,
    ) -> bool {
        if depth >= Self::EXPRESSION_DEPTH {
            return false;
        }
        let Some(AnchorTarget::Local { path, name_range }) =
            self.anchor_target(file, written, tokens[index].range.start())
        else {
            return false;
        };
        if path != file.path {
            return false;
        }
        let Some(declaration) = tokens.iter().position(|token| token.range == name_range) else {
            return false;
        };
        declaration_initializer(tokens, file.document.text(), declaration)
            .is_some_and(|end| self.expression_is_object_literal(file, tokens, end, depth + 1))
    }

    /// Whether the `this` at `index` belongs to an **object literal**: its
    /// innermost enclosing body is one, or a method of one.
    fn this_is_object_literal(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> bool {
        let text = file.document.text();
        let mut at = index;
        for _ in 0..GROUP_DEPTH {
            let Some(open) = enclosing_group(tokens, at) else {
                return false;
            };
            match this_group(tokens, text, open, &file.braces) {
                ThisGroup::Transparent => at = open,
                ThisGroup::ObjectLiteral => return true,
                // A type body's own body is the member's `this`, not a
                // literal's; anything else is not provable.
                ThisGroup::TypeBody { .. } => return false,
                // An unplaced brace is no proven literal: the walk stops on
                // the unproven shape rather than answer the outer literal.
                ThisGroup::Unknown => return false,
                ThisGroup::FunctionLike => {
                    return matches!(
                        enclosing_group(tokens, open).map(|owner| this_group(
                            tokens,
                            text,
                            owner,
                            &file.braces
                        )),
                        Some(ThisGroup::ObjectLiteral)
                    );
                }
            }
        }
        false
    }

    /// The brace group of the **object literal** the expression ending at `end`
    /// provably produces, as `(open, close)` — the same walk as
    /// [`Self::expression_is_object_literal`], with the group instead of a
    /// boolean (`R0-OBJECT-PROPERTY-SYMBOL`).
    pub(super) fn object_literal_group_for_receiver(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        end: usize,
        depth: usize,
    ) -> Option<(usize, usize)> {
        if depth >= Self::EXPRESSION_DEPTH {
            return None;
        }
        let text = file.document.text();
        match tokens.get(end)?.kind {
            // A class expression also ends at `}`, but it is a type body, not a
            // literal: the receiver proof reads it as one.
            TokenKind::RBrace => {
                if class_expression_body(file, tokens[end].range.end()).is_some() {
                    return None;
                }
                let open = matching_group_start(tokens, end)?;
                Some((open, end))
            }
            TokenKind::Ident => {
                let written = token_text(text, tokens[end].range);
                match crate::analysis::arkui::is_this_receiver(written) {
                    true => self.enclosing_object_literal_group(file, tokens, end),
                    false => self.name_object_literal_group(file, tokens, end, written, depth),
                }
            }
            _ => None,
        }
    }

    /// The brace group of the literal the `this` at `index` belongs to: the
    /// group-returning form of [`Self::this_is_object_literal`], so a caret on
    /// `this.run` inside `{ run() { return this.run; } }` names that literal's
    /// property.
    fn enclosing_object_literal_group(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
    ) -> Option<(usize, usize)> {
        let text = file.document.text();
        let mut at = index;
        for _ in 0..GROUP_DEPTH {
            let open = enclosing_group(tokens, at)?;
            match this_group(tokens, text, open, &file.braces) {
                ThisGroup::Transparent => at = open,
                ThisGroup::ObjectLiteral => return Some((open, matching_group_end(tokens, open)?)),
                // A type body's own body is the member's `this`, not a
                // literal's.
                ThisGroup::TypeBody { .. } => return None,
                // An unplaced brace proves no literal group.
                ThisGroup::Unknown => return None,
                ThisGroup::FunctionLike => {
                    let owner = enclosing_group(tokens, open)?;
                    return match this_group(tokens, text, owner, &file.braces) {
                        ThisGroup::ObjectLiteral => {
                            Some((owner, matching_group_end(tokens, owner)?))
                        }
                        _ => None,
                    };
                }
            }
        }
        None
    }

    /// The brace group of the literal the name at `index` is declared with:
    /// the group-returning form of [`Self::name_is_object_literal`].
    fn name_object_literal_group(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        written: &str,
        depth: usize,
    ) -> Option<(usize, usize)> {
        if depth >= Self::EXPRESSION_DEPTH {
            return None;
        }
        let Some(AnchorTarget::Local { path, name_range }) =
            self.anchor_target(file, written, tokens[index].range.start())
        else {
            return None;
        };
        if path != file.path {
            return None;
        }
        let declaration = tokens.iter().position(|token| token.range == name_range)?;
        let end = declaration_initializer(tokens, file.document.text(), declaration)?;
        self.object_literal_group_for_receiver(file, tokens, end, depth + 1)
    }

    /// The property key of the **object literal** braced by `open`/`close` that
    /// spells `name`, if one does: a `{ name: … }` / `{ name() {} }` /
    /// `{ get name() {} }` member, or the **shorthand** `{ name }`.
    ///
    /// Only the group's own top level is read — a key nested in a property value
    /// (`{ a: { name: 1 } }`) is another object's property — and a computed
    /// `{ [name]: … }` key is deliberately not matched: its name is an
    /// expression this layer cannot fold, so the property fails closed
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    pub(super) fn object_literal_key(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        close: usize,
        name: &str,
    ) -> Option<ObjectProperty> {
        if tokens.get(open)?.kind != TokenKind::LBrace || close <= open {
            return None;
        }
        let text = file.document.text();
        let mut depth = 0usize;
        let mut index = open + 1;
        while index < close {
            match tokens[index].kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                    depth += 1;
                    index += 1;
                    continue;
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                    index += 1;
                    continue;
                }
                _ => {}
            }
            if depth == 0
                && tokens[index].kind == TokenKind::Ident
                && token_text(text, tokens[index].range) == name
            {
                if object_literal_property_name(file, tokens, index, name) {
                    return Some(ObjectProperty {
                        key: tokens[index].range,
                        shorthand: false,
                        open,
                        close,
                    });
                }
                let before = index.checked_sub(1).map(|at| tokens[at].kind);
                let after = tokens.get(index + 1).map(|token| token.kind);
                if matches!(before, Some(TokenKind::LBrace | TokenKind::Comma))
                    && matches!(after, Some(TokenKind::Comma | TokenKind::RBrace))
                {
                    return Some(ObjectProperty {
                        key: tokens[index].range,
                        shorthand: true,
                        open,
                        close,
                    });
                }
            }
            index += 1;
        }
        None
    }

    /// Whether the brace group at `open` is an **object literal in value
    /// position**: the group classifies as one ([`this_group`]) and its key
    /// occurrence sits in the value declaration space. An object *type*
    /// (`type T = { … }`, an annotation) is the same brace shape in the type
    /// space, so the space is what keeps a type member out of the family — and
    /// an **import/export clause** (`import { a }`, `export { a }`,
    /// `export type { a }`) is another brace shape [`this_group`] cannot tell
    /// from a literal, so its keyword is checked too.
    pub(super) fn object_literal_group_is_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        open: usize,
        namespace: Namespace,
    ) -> bool {
        if namespace != Namespace::Value {
            return false;
        }
        let text = file.document.text();
        if let Some(keyword) = open
            .checked_sub(1)
            .map(|index| token_text(text, tokens[index].range))
            && matches!(keyword, "import" | "export" | "type")
        {
            return false;
        }
        // An **unplaced** brace ([`ThisGroup::Unknown`]) is no value literal:
        // its key and shorthand readers must refuse the edit rather than treat
        // it as one (`Navigation::rename_refuses_unplaced_shorthand`).
        matches!(
            this_group(tokens, text, open, &file.braces),
            ThisGroup::ObjectLiteral
        )
    }

    /// The **object-property spelling** the token at `index` is, if it is one:
    /// the key token of a value object literal, a dotted access
    /// (`o.name`, `this.name` inside a literal's own method), a string-key
    /// access (`o['name']`) or an object binding pattern key
    /// (`const { name } = o`), with the declaring key token as the identity.
    ///
    /// Only a receiver this layer can prove produces **the same file's** object
    /// literal resolves; a receiver that is a parameter, a call result or a
    /// name from another file answers `None` — the caller fails closed rather
    /// than answer a property of unknown provenance
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    pub(super) fn object_property_spelling(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> Option<ObjectPropertySpelling> {
        let text = file.document.text();
        if tokens.get(index)?.kind == TokenKind::String {
            let range = string_key_range(text, tokens, index, name)?;
            let receiver = index.checked_sub(2)?;
            let (open, close) =
                self.object_literal_group_for_receiver(file, tokens, receiver, 0)?;
            let property = self.object_literal_key(file, tokens, open, close, name)?;
            return Some(ObjectPropertySpelling {
                identity: property.key,
                range,
                preserve_local: false,
            });
        }
        if tokens.get(index)?.kind != TokenKind::Ident
            || token_text(text, tokens[index].range) != name
        {
            return None;
        }
        if is_property_access(tokens, index) {
            let receiver = index.checked_sub(2)?;
            let (open, close) =
                self.object_literal_group_for_receiver(file, tokens, receiver, 0)?;
            let property = self.object_literal_key(file, tokens, open, close, name)?;
            return Some(ObjectPropertySpelling {
                identity: property.key,
                range: tokens[index].range,
                preserve_local: false,
            });
        }
        // A **destructuring assignment target** (`({ name } = o)`) declares no
        // property: the token assigns to a local that already exists, and the
        // local direction owns it ([`assignment_pattern_shorthand`]). Read as
        // the literal's key it renamed the **property** instead — the opposite
        // direction, silently so while the source is `any`.
        if assignment_pattern_shorthand(file, tokens, index, name) {
            return None;
        }
        if let Some(key) = destructured_key(text, tokens, index, name) {
            let end = match key.source {
                PatternSource::Declarator {
                    receiver_end: Some(end),
                    ..
                } => end,
                // A parameter's pattern reads a type, a `for`-head pattern an
                // element type this layer does not model: neither is an object
                // literal, so the key names no property this layer can place.
                _ => return None,
            };
            let (open, close) = self.object_literal_group_for_receiver(file, tokens, end, 0)?;
            let property = self.object_literal_key(file, tokens, open, close, name)?;
            return Some(ObjectPropertySpelling {
                identity: property.key,
                range: tokens[index].range,
                preserve_local: key.shorthand,
            });
        }
        // The declaration key token itself.
        let open = enclosing_group(tokens, index)?;
        let close = matching_group_end(tokens, open)?;
        let namespace = file.namespaces.namespace_at(tokens[index].range.start());
        if !self.object_literal_group_is_value(file, tokens, open, namespace) {
            return None;
        }
        let property = self.object_literal_key(file, tokens, open, close, name)?;
        (property.key == tokens[index].range).then_some(ObjectPropertySpelling {
            identity: property.key,
            range: tokens[index].range,
            preserve_local: property.shorthand,
        })
    }

    /// The **object-literal property declared at `name_range`** of `file`, when
    /// that range is a value object literal's property key: the pair the
    /// occurrence scan and the export-reachability edge key on
    /// (`R0-OBJECT-PROPERTY-SYMBOL`).
    ///
    /// A **binding pattern key** is not a property declaration even though its
    /// brace group and token shape match a shorthand literal's: the key of
    /// `const { m } = …` *reads* a property (its spelling is
    /// [`Self::object_property_spelling`]'s pattern-key clause) and *binds* the
    /// local `m` — it is the local's own declaration token, which the scope
    /// declares. Reading it as the literal's own key would key the local's
    /// identity on a property and rename the key when the local was asked for.
    /// The scope is what separates the two: a token a scope declares is no
    /// literal key.
    pub(super) fn object_literal_declaration_property(
        &self,
        file: &Arc<LoadedModule>,
        name_range: TextRange,
        name: &str,
    ) -> Option<ObjectProperty> {
        if binding_at(&file.scope, name_range.start()).is_some() {
            return None;
        }
        let tokens = self.tokens(file);
        let index = tokens.iter().position(|token| token.range == name_range)?;
        if tokens[index].kind != TokenKind::Ident
            || token_text(file.document.text(), name_range) != name
        {
            return None;
        }
        let open = enclosing_group(&tokens, index)?;
        let close = matching_group_end(&tokens, open)?;
        let namespace = file.namespaces.namespace_at(name_range.start());
        if !self.object_literal_group_is_value(file, &tokens, open, namespace) {
            return None;
        }
        let property = self.object_literal_key(file, &tokens, open, close, name)?;
        (property.key == name_range).then_some(property)
    }

    /// Whether the token at `index` is the **shorthand value** of a value object
    /// literal (`const o = { m }`, `return { m }`, `{ inner: { m } }`): the
    /// token reads the local it spells, and its own name is the literal's
    /// property. The local's rename has to keep that key
    /// ([`super::EditShape::KeepKey`]) — rewriting the token alone would rename the
    /// property instead (`{ renamed }`, which changes the object's shape).
    ///
    /// The shape reader is [`Self::object_literal_key`]'s own: the group must be
    /// a value-position `{ … }` and the token must be its shorthand member. A
    /// non-shorthand key, a block, an object *type* and a token of any other
    /// position answer `false`. The binding-pattern key is the *other* side of
    /// the same shape, detected by [`destructured_shorthand_key`] and handled
    /// together with this one by [`Self::local_shorthand`].
    pub(super) fn object_literal_shorthand_value(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> bool {
        if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Ident)
            || token_text(file.document.text(), tokens[index].range) != name
        {
            return false;
        }
        let Some(open) = enclosing_group(tokens, index) else {
            return false;
        };
        let Some(close) = matching_group_end(tokens, open) else {
            return false;
        };
        let namespace = file.namespaces.namespace_at(tokens[index].range.start());
        if !self.object_literal_group_is_value(file, tokens, open, namespace) {
            return false;
        }
        self.object_literal_key(file, tokens, open, close, name)
            .is_some_and(|property| property.shorthand && property.key == tokens[index].range)
    }

    /// Whether the token at `index` is the **local side of a shorthand**: the
    /// read of a local in a value object literal (`const o = { m }`), the
    /// binding of a local in an object pattern that does not spell the key
    /// separately (`const { m } = o`, `function f({ m }: T)`), or the assignment
    /// to one in a destructuring **assignment target** (`({ m } = o)`,
    /// [`assignment_pattern_shorthand`]). Renaming the local keeps the property
    /// key it also spells ([`super::EditShape::KeepKey`]).
    ///
    /// The shorthand **member** direction (`const { m } = o` renamed through the
    /// property) preserves the opposite side ([`super::EditShape::KeepLocal`])
    /// and is classified by
    /// [`SpellingClause::DestructuredKey`](super::spelling::SpellingClause)
    /// instead; a non-shorthand token answers `false` here either way.
    pub(super) fn local_shorthand(
        &self,
        file: &Arc<LoadedModule>,
        tokens: &[Token],
        index: usize,
        name: &str,
    ) -> bool {
        self.object_literal_shorthand_value(file, tokens, index, name)
            || destructured_shorthand_key(file, tokens, index, name)
            || assignment_pattern_shorthand(file, tokens, index, name)
    }

    /// [`Self::local_shorthand`] keyed by a declaration's own name token: whether
    /// the token at `name_range` is the **local side of a shorthand**. The
    /// declaration occurrence has no index of its own, so the token run is
    /// searched once for it.
    pub(super) fn local_shorthand_declaration(
        &self,
        file: &Arc<LoadedModule>,
        name_range: TextRange,
        name: &str,
    ) -> bool {
        let tokens = self.tokens(file);
        let Some(index) = tokens.iter().position(|token| token.range == name_range) else {
            return false;
        };
        self.local_shorthand(file, &tokens, index, name)
    }
}
