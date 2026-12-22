//! The member-head lookahead: one table for "can this token open a member head
//! after a modifier keyword?".
//!
//! Two layers answer that question with this table. The parser asks it while it
//! decides whether a leading keyword is a modifier or the member's own name —
//! that decision fixes the CST shape, so `class A { static x = 1 }` is a member
//! `x` with a `static` modifier while `class A { static: number = 1 }`,
//! `class A { static() {} }` and `class A { static = 1 }` declare members named
//! `static` (`syntax/parser/item.rs::current_is_modifier` and the
//! `export`/`const` gates in `parse_item_inner`). A CST consumer above the
//! parser asks the same question about emitted tokens:
//! `analysis/type_body.rs::read_member` skips a leading modifier keyword only
//! while a member head can still follow it.
//!
//! The table lives here so neither layer carries its own copy: before
//! the analysis side's copy was kept in step only by an agreement corpus, so
//! adding a token class to one side could silently change how
//! `{ readonly id: number }` and `{ readonly: number }` read on the other.
//!
//! Not every reader of a member head shares this table. The one that does not is
//! [`starts_reference_member_head`], the second half of the same question:
//! `features/navigation/tokens.rs`'s `is_static_modifier` reads **that** table,
//! so a class added to [`starts_member_head`] arrives there unless it is one of
//! the reference-rejected recovery pair ( removed the six-class set
//! that could disagree on `static #x = 1`).
//!
//! This module owns both halves: [`starts_member_head`] and
//! [`starts_reference_member_head`]. The words are
//! [`is_member_modifier_keyword`] (the reference's `isModifierKind` vocabulary
//! the lookahead skips while looking for the name behind a keyword),
//! [`is_member_modifier`] (the subset the parser records as a member node's
//! leading modifiers — exactly the words `analysis/type_body.rs::read_member`
//! must keep out of a name) and [`is_declaration_modifier`] (a different
//! question: the words a *declaration head run*, accessor keywords included, may
//! spell before the declaration's own name, ). The declaration
//! vocabulary lives here too so no consumer carries a table of its own.
//!
//! One parser gate deliberately does not read this module's token table:
//! `parser/types.rs::parse_type_literal_member` peels `readonly` before anything
//! but the member continuations `:`/`?`/`(`, which is narrower than
//! [`starts_member_head`]. Sharing it would change the CST of
//! `type T = { readonly<T>(x: T): void }`, so that gate keeps its own shape and
//! says why.

use super::lexer::TokenKind;

/// Whether `kind` can start a member head after a modifier keyword: a name
/// (`Ident`, a private name), a literal property name, a computed name (`[`),
/// a generator `*`, a member decorator, or a body brace.
///
/// The brace keeps the ECMAScript **static initialization block** shape
/// (`class A { static { } }`), which the default TypeScript parse (and vanilla
/// TypeScript 4.9.5) reads as a `ClassStaticBlockDeclaration` with no
/// diagnostics, and this crate models the block's static `this`.
/// Both committed reference drivers instead pass compiler options as
/// `createSourceFile`'s sixth argument, which selects this build's
/// ETS-restricted parse and reads the same input as recovery; that parse-mode
/// ownership question is registered as the follow-up, and the divergence
/// is pinned by `tests/syntax/parser.rs`. The decorator keeps
/// `public @dec x` on its existing `ExpressionExpected` recovery instead of
/// swallowing the decorated member into a statement (the reference reports
/// `';' expected.` on the same `@`).
pub const fn starts_member_head(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident
            | TokenKind::PrivateIdent
            | TokenKind::String
            | TokenKind::Number
            | TokenKind::BigInt
            | TokenKind::At
            | TokenKind::LBracket
            | TokenKind::Star
            | TokenKind::LBrace
    )
}

/// Whether `kind` can start a member head in the **reference's** grammar:
/// [`starts_member_head`] without the two classes it accepts only so the parser
/// can recover invalid input.
///
/// [`starts_member_head`] is deliberately wider than the reference on exactly
/// `BigInt` and `At`:
///
/// * `static 1n = 1` — the reference rejects a BigInt property name (vanilla TS
///   4.9.5 reports TS 1434 + 1068 + 1128; DevEco's ETS build reports TS 1005 +
///   1128) and reads `static` as the member's own name. The parser's lookahead
///   accepts `1n` so the element is not swallowed into a statement, and its
///   member is an unnamed `Statement`;
/// * `static @dec x = 1` and `public @dec x` — a decorator may not follow a
///   keyword (TS 1436 in vanilla; `';' expected.` on the `@` in the ETS build);
///   the reference reads the keyword as the name and parses `@dec x` as its own
///   decorated member. The parser accepts `At` to keep that recovery.
///
/// Every other class is a member head in both grammars. In particular the
/// reference parses `static #x = 1` and `static #m() {}` as **static private**
/// members with zero diagnostics, so `PrivateIdent` belongs to this set — and
/// to [`starts_member_head`] — while navigation subset used to
/// miss it and read those elements as the instance side.
///
/// A consumer that answers "is this keyword the member's own name or its
/// modifier?" — `features::navigation`'s `static` side walk — must ask this
/// predicate rather than the wider table: on the two recovery classes the
/// reference's answer is that the keyword **is** the name. A consumer that only
/// has to decide whether a member head may follow (the parser's lookahead, the
/// analysis member reader) keeps [`starts_member_head`].
pub const fn starts_reference_member_head(kind: TokenKind) -> bool {
    match kind {
        TokenKind::BigInt | TokenKind::At => false,
        _ => starts_member_head(kind),
    }
}

/// The reference's `isModifierKind` vocabulary: every word that may precede a
/// member head as a modifier.
///
/// This is the member-start lookahead's word table — it skips these words, and
/// only these, while it looks for the name behind them, and
/// [`is_class_member_modifier_keyword`] names the subset that is a member start
/// on its own (`isClassMemberModifier`).
pub fn is_member_modifier_keyword(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "accessor"
            | "async"
            | "const"
            | "declare"
            | "default"
            | "export"
            | "in"
            | "out"
            | "override"
            | "private"
            | "protected"
            | "public"
            | "readonly"
            | "static"
    )
}

/// [`is_member_modifier_keyword`] plus the two words that are modifiers only
/// in the explicit static ETS grammar.
///
/// `native` and `final` are ordinary identifiers in ArkTS 1.1, TypeScript and
/// JavaScript (`let final = 1`, `class A { native: string }`); the static ETS
/// grammar classifies them as modifier keywords only in that mode. The parser
/// therefore asks this table only when [`crate::LanguageMode::EtsStatic`] is
/// selected.
pub fn is_ets_static_member_modifier_keyword(word: &str) -> bool {
    is_member_modifier_keyword(word) || matches!(word, "native" | "final")
}

/// The subset of [`is_member_modifier_keyword`] that is a member start on its
/// own (`isClassMemberModifier`).
pub fn is_class_member_modifier_keyword(word: &str) -> bool {
    matches!(
        word,
        "accessor" | "override" | "private" | "protected" | "public" | "readonly" | "static"
    )
}

/// [`is_class_member_modifier_keyword`] plus `native`/`final` under static ETS.
///
/// The static words are member starts on their own only so the parser keeps
/// `class A { native = 1 }` / `class A { final: int }` reading the word as the
/// member's own name instead of member-start junk; when a member head follows,
/// [`crate::parser::State::current_is_modifier`] peels it as a modifier.
pub fn is_ets_static_class_member_modifier_keyword(word: &str) -> bool {
    is_class_member_modifier_keyword(word) || matches!(word, "native" | "final")
}

/// The words the parser records as a member node's leading modifier tokens —
/// and therefore the words `analysis/type_body.rs::read_member` must keep out
/// of a member's name.
///
/// This is [`is_member_modifier_keyword`] minus the two words the parser does
/// not peel at a member head, so the two layers answer "is this keyword a
/// modifier or the member's own name?" with one word table:
///
/// * `const` opens a member-body *declaration* instead
///   (`class A { const x = 1 }` is a variable declaration), so it never leads a
///   member node;
/// * `default` is lookahead vocabulary only: a member led by it keeps the
///   keyword as its name.
///
/// `out` **is** peeled at a member head. Both committed reference
/// drivers pass compiler options as `createSourceFile`'s sixth argument and so
/// read the ETS-restricted parse, which agrees with the default parse and
/// vanilla TS here: `interface I { out x: number }` is one `PropertySignature`
/// `x` `[14,27)` carrying an `OutKeyword` `[14,17)` child and no parse
/// diagnostic, and `class A { out y: string }` is the same shape on a
/// `PropertyDeclaration`. Peeling is **member-position only**: the parser's
/// `current_is_modifier` gates `out` through the member context exactly like
/// `in`, so a module-level `let out = 1`, a parameter `out`, and a member
/// *named* `out` (`class A { out = 1 }`, `interface I { out: number }`) keep
/// the word an identifier. Peeling it here without that gate would turn every
/// module-level `out` into a modifier.
pub fn is_member_modifier(word: &str) -> bool {
    is_member_modifier_keyword(word) && !matches!(word, "const" | "default")
}

/// [`is_member_modifier`] plus the two static-ETS-only modifier words.
pub fn is_ets_static_member_modifier(word: &str) -> bool {
    is_member_modifier(word) || matches!(word, "native" | "final")
}

/// Whether `word` still modifies a member head that a line break separates it
/// from — the reference's one same-line exception.
///
/// The reference types `static` separately: its `tryParseModifier` calls
/// `nextTokenCanFollowModifier` for every modifier, whose default arm is
/// `nextTokenIsOnSameLineAndCanFollowModifier`; only the `static` arm drops the
/// same-line half (`nextToken()` then `canFollowModifier()`). So `static` is a
/// modifier across a break while the other peel words are the member's own
/// name. Measured with the committed driver (DevEco 26.0.0.851, ETS restricted
/// parse): `class A { static\n x = 1 }` is **one** member (`x` [18,23), the
/// member [10,23)), while `class A { public\n x = 1 }` is **two**
/// (`public` [10,16), `x` [18,23)) and every other peel word besides `static`
/// behaves like `public` on a break **except `accessor`**. The 5-argument
/// default parse and
/// vanilla TS 4.9.5 agree with the restricted driver on every one of those
/// rows but `accessor\n x`: there both read **one** modifier-led member
/// (`x` [10,25), `accessor` the modifier), while the restricted parse reads
/// the two-member shape. takes the committed restricted driver as
/// the authority, so this implementation follows it there too; the same-line
/// `override`/`accessor` rows keep the default/vanilla shape (the registered
/// boundary). The newline shapes above carry no parse diagnostic in either
/// parser.
///
/// This is **not** a second word table: it answers "does the one measured
/// exception apply?" for the caller's single word, and the callers still take
/// their peel set from [`is_member_modifier`]. Encoding the exception as a list
/// of gated words instead would duplicate that set.
pub fn modifier_survives_line_break(word: &str) -> bool {
    word == "static"
}

/// The words a **declaration-head run** may spell before the declaration's own
/// name — the vocabulary the language server's `async`-modifier walk
/// (`analysis/receiver.rs`'s `declaration_is_async`) and its navigation head
/// walks (`features/navigation/tokens.rs`'s `member_side` and
/// `features/navigation/syntax_regions.rs`'s
/// `declaration_initializer_is_value`) step over.
///
/// This answers a *different* question from [`is_member_modifier`], and the two
/// sets are neither subsets nor supersets of each other:
///
/// * `get` and `set` are in this set and not in the peel set: they are accessor
///   keywords rather than modifiers, so the parser never records them as a
///   member node's leading modifier — but they *do* sit between a member's
///   modifiers and its name (`static get m()`), which is exactly the run these
///   walks step over;
/// * `export` and `in` are in the peel set and not here: both can lead a
///   *member* head the parser peels, while the declaration heads these walks
///   read (`async function make()`, class fields, parameters) spell neither
///   between `async` and the name they are looking for;
/// * `out` is in **both** sets: the parser peels it at a member
///   head, so a member's head may spell it between the other modifiers and the
///   name (`static out y`). The member-side walk must step over it for the same
///   reason it steps over `static`; with `out` missing there, the walk stops on
///   the keyword and `static out y` would be read as an instance member.
///
/// The third set is [`is_member_modifier_keyword`]'s 15-word vocabulary, which
/// is the lookahead's table, not a peel or walk set; `const` and `default` are
/// lookahead-only words in all three readers.
///
/// The words used to live in `analysis/receiver.rs` as a private-looking
/// `pub fn is_declaration_modifier` that its consumers reached through
/// `features/navigation/tokens.rs`, so the third answer to "which words are
/// member modifiers?" had its own definition outside this module.
/// It lives here now, beside the two tables it must not be confused with, and
/// `receiver` imports it.
pub fn is_declaration_modifier(word: &str) -> bool {
    matches!(
        word,
        "static"
            | "public"
            | "private"
            | "protected"
            | "readonly"
            | "abstract"
            | "declare"
            | "override"
            | "out"
            | "async"
            | "get"
            | "set"
            | "accessor"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table is the contract the parser and the analysis-side member reader
    /// share: a token class added or removed here changes the parser's CST shape
    /// *and* the analysis-side member name, so the set is pinned rather than left
    /// implicit in a `matches!` a reader has to re-derive. Navigation's `static`
    /// side walk reads [`starts_reference_member_head`] instead and
    /// pins that relation in its own test.
    #[test]
    fn the_member_head_table_is_pinned() {
        for kind in [
            TokenKind::Ident,
            TokenKind::PrivateIdent,
            TokenKind::String,
            TokenKind::Number,
            TokenKind::BigInt,
            TokenKind::At,
            TokenKind::LBracket,
            TokenKind::Star,
            TokenKind::LBrace,
        ] {
            assert!(starts_member_head(kind), "{kind:?} starts a member head");
        }
        // A member continuation is not a member start: these are exactly the
        // tokens that decide the keyword before them was the member's own name.
        for kind in [
            TokenKind::Colon,
            TokenKind::Question,
            TokenKind::LParen,
            TokenKind::Lt,
            TokenKind::Eq,
            TokenKind::Semi,
            TokenKind::Comma,
            TokenKind::RBrace,
            TokenKind::RBracket,
            TokenKind::Eof,
        ] {
            assert!(!starts_member_head(kind), "{kind:?} is not a member head");
        }
    }

    /// The words are the other half of the same contract: the
    /// reference's lookahead vocabulary, the subset that is a member start on
    /// its own, and the peel set — the words the parser records as a member
    /// node's leading modifiers, which the analysis-side member reader must
    /// keep out of a name. Each set is pinned rather than left implicit, and
    /// the peel set is asserted to be the vocabulary minus exactly the two
    /// words the parser does not peel.
    #[test]
    fn the_member_modifier_word_tables_are_pinned() {
        /// The reference's `isModifierKind` vocabulary, in table order.
        const VOCABULARY: [&str; 15] = [
            "abstract",
            "accessor",
            "async",
            "const",
            "declare",
            "default",
            "export",
            "in",
            "out",
            "override",
            "private",
            "protected",
            "public",
            "readonly",
            "static",
        ];
        /// `isClassMemberModifier`, vocabulary order.
        const CLASS_MEMBER_STARTS: [&str; 7] = [
            "accessor",
            "override",
            "private",
            "protected",
            "public",
            "readonly",
            "static",
        ];
        /// The peeled set, vocabulary order.
        const PEELED: [&str; 13] = [
            "abstract",
            "accessor",
            "async",
            "declare",
            "export",
            "in",
            "out",
            "override",
            "private",
            "protected",
            "public",
            "readonly",
            "static",
        ];

        for word in VOCABULARY {
            assert!(is_member_modifier_keyword(word), "{word}: vocabulary");
        }
        for word in [
            "get", "set", "new", "let", "var", "type", "class", "function", "if", "await", "",
        ] {
            assert!(
                !is_member_modifier_keyword(word),
                "{word} is not a member-modifier keyword"
            );
        }

        let decided: Vec<&str> = VOCABULARY
            .into_iter()
            .filter(|word| is_member_modifier(word))
            .collect();
        assert_eq!(
            decided, PEELED,
            "the peel set is the vocabulary minus the two non-peeled words"
        );
        let member_starts: Vec<&str> = VOCABULARY
            .into_iter()
            .filter(|word| is_class_member_modifier_keyword(word))
            .collect();
        assert_eq!(member_starts, CLASS_MEMBER_STARTS);
    }

    /// The static-ETS tables add exactly `native` and `final` to each ordinary
    /// table, so the static mode cannot change how an existing modifier or
    /// member name reads.
    #[test]
    fn the_static_tables_add_only_native_and_final() {
        for word in ["native", "final"] {
            assert!(is_ets_static_member_modifier_keyword(word), "{word}");
            assert!(is_ets_static_member_modifier(word), "{word}");
            assert!(is_ets_static_class_member_modifier_keyword(word), "{word}");
            assert!(!is_member_modifier_keyword(word), "{word}");
            assert!(!is_member_modifier(word), "{word}");
            assert!(!is_class_member_modifier_keyword(word), "{word}");
        }
        for word in [
            "abstract",
            "accessor",
            "async",
            "const",
            "declare",
            "default",
            "export",
            "in",
            "out",
            "override",
            "private",
            "protected",
            "public",
            "readonly",
            "static",
        ] {
            assert_eq!(
                is_ets_static_member_modifier_keyword(word),
                is_member_modifier_keyword(word),
                "{word}"
            );
            assert_eq!(
                is_ets_static_member_modifier(word),
                is_member_modifier(word),
                "{word}"
            );
            assert_eq!(
                is_ets_static_class_member_modifier_keyword(word),
                is_class_member_modifier_keyword(word),
                "{word}"
            );
        }
    }

    /// the declaration-head **walk** vocabulary used to be a third,
    /// separately defined word list in `analysis/receiver.rs`. It lives here
    /// now, and its asymmetries against the peel set are pinned word for word:
    /// dropping `get`/`set` would break the head walk over `static get m()`,
    /// adding `export`/`in` would change which heads that walk accepts, and
    /// `out` is in both sets because the parser peels it at a member head
    /// The relation is asserted structurally as well as by name,
    /// so a later edit cannot reunite the two sets by accident.
    #[test]
    fn the_declaration_head_walk_words_are_pinned() {
        /// Table order of [`is_declaration_modifier`].
        const WALKED: [&str; 13] = [
            "static",
            "public",
            "private",
            "protected",
            "readonly",
            "abstract",
            "declare",
            "override",
            "out",
            "async",
            "get",
            "set",
            "accessor",
        ];
        /// The reference's `isModifierKind` vocabulary, table order.
        const VOCABULARY: [&str; 15] = [
            "abstract",
            "accessor",
            "async",
            "const",
            "declare",
            "default",
            "export",
            "in",
            "out",
            "override",
            "private",
            "protected",
            "public",
            "readonly",
            "static",
        ];

        // `get`/`set` are not in the lookahead vocabulary, so the candidate
        // list is the vocabulary plus those two accessor keywords.
        let mut walked: Vec<&str> = VOCABULARY
            .into_iter()
            .chain(["get", "set"])
            .filter(|word| is_declaration_modifier(word))
            .collect();
        walked.sort_unstable();
        let mut expected = WALKED;
        expected.sort_unstable();
        assert_eq!(walked, expected, "the walk vocabulary is pinned");

        // `get`/`set` are walk words and not peel words: they are accessor
        // keywords sitting between a member's modifiers and its name.
        for word in ["get", "set"] {
            assert!(is_declaration_modifier(word), "{word} is a walk word");
            assert!(
                !is_member_modifier(word),
                "{word} is not a word the parser peels into a member node"
            );
        }
        // `export`/`in` are peel words and not walk words: both can lead a
        // member head the parser peels, while the declaration heads the walks
        // read spell neither between `async` and the name.
        for word in ["export", "in"] {
            assert!(is_member_modifier(word), "{word} is a peel word");
            assert!(
                !is_declaration_modifier(word),
                "{word} is not a declaration-head walk word"
            );
        }
        // `out` is in both sets: the parser peels it at a member head, so the
        // side walk must step over it in `static out y`.
        assert!(is_member_modifier("out"), "out is a peel word");
        assert!(
            is_declaration_modifier("out"),
            "out is a declaration-head walk word"
        );
        // The lookahead-only words are in no peel or walk set.
        for word in ["const", "default"] {
            assert!(!is_member_modifier(word), "{word}: lookahead only");
            assert!(
                !is_declaration_modifier(word),
                "{word}: not a declaration-head walk word"
            );
        }
        // The structural relation the two sets must keep:
        // walked = (peeled − {export, in}) ∪ {get, set}.
        let mut derived: Vec<&str> = VOCABULARY
            .into_iter()
            .chain(["get", "set"])
            .filter(|word| {
                (is_member_modifier(word) && !matches!(*word, "export" | "in"))
                    || matches!(*word, "get" | "set")
            })
            .collect();
        derived.sort_unstable();
        assert_eq!(
            derived, expected,
            "walk set = (peel set - {{export, in}}) + {{get, set}}"
        );
        for word in [
            "new", "let", "var", "type", "class", "function", "if", "await", "",
        ] {
            assert!(
                !is_declaration_modifier(word),
                "{word} is not a declaration-head walk word"
            );
        }
    }

    /// the reference's member-head classes are the shared table's
    /// minus its two recovery classes. Both the difference and the reason are
    /// pinned, so a reader of either table sees the relation without having to
    /// re-derive it from a probe.
    #[test]
    fn the_reference_member_head_table_drops_the_two_recovery_classes() {
        for kind in [
            TokenKind::Ident,
            TokenKind::PrivateIdent,
            TokenKind::String,
            TokenKind::Number,
            TokenKind::LBracket,
            TokenKind::Star,
            TokenKind::LBrace,
        ] {
            assert!(
                starts_reference_member_head(kind),
                "{kind:?} is a member head in the reference too"
            );
            assert!(
                starts_member_head(kind),
                "{kind:?} stays in the shared table"
            );
        }
        // The difference is exactly the two classes the reference rejects: a
        // BigInt property name and a decorator behind a keyword.
        for kind in [TokenKind::BigInt, TokenKind::At] {
            assert!(
                !starts_reference_member_head(kind),
                "{kind:?} is a parser recovery class, not a reference member head"
            );
            assert!(
                starts_member_head(kind),
                "{kind:?} stays in the shared table for that recovery"
            );
        }
        // And the classes that are not member heads are not member heads for
        // either table.
        for kind in [
            TokenKind::Colon,
            TokenKind::Question,
            TokenKind::LParen,
            TokenKind::Lt,
            TokenKind::Eq,
            TokenKind::Semi,
            TokenKind::Comma,
            TokenKind::RBrace,
            TokenKind::RBracket,
            TokenKind::Eof,
        ] {
            assert!(
                !starts_reference_member_head(kind),
                "{kind:?} is not a member head"
            );
        }
    }

    /// the reference's same-line rule has exactly one exception,
    /// and it is a property of the word, not of the caller. Pinned against the
    /// peel set so the exception cannot grow into a second word table: every
    /// peel word except `static` must end its element at a line break, and
    /// `static` is the only word the exception admits.
    #[test]
    fn only_static_survives_a_line_break_before_the_member_head() {
        assert!(
            modifier_survives_line_break("static"),
            "static stays a modifier across a break (the reference measurement)"
        );
        for word in [
            "abstract",
            "accessor",
            "async",
            "declare",
            "export",
            "in",
            "out",
            "override",
            "private",
            "protected",
            "public",
            "readonly",
        ] {
            assert!(is_member_modifier(word), "{word} is a peel word");
            assert!(
                !modifier_survives_line_break(word),
                "{word} is the member's own name after a break"
            );
        }
        // The exception is drawn from the peel set, so it is not a second
        // vocabulary: no lookahead-only or non-modifier word is admitted.
        for word in ["const", "default", "get", "set", "x", ""] {
            assert!(
                !modifier_survives_line_break(word),
                "{word:?} is not a modifier with the exception"
            );
        }
    }
}
