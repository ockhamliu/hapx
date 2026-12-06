//! The scanner's reserved-word table — the words that cannot be a binding
//! identifier.
//!
//! One implementation, shared by every layer that has to make that call: the
//! parser (`syntax/parser/**` decides whether a shorthand binding, a class
//! member name, or an import clause's `type` can be a name), and the two
//! import-clause readers above it (`analysis/item_tree.rs`,
//! `analysis/module_graph.rs`). Before this module the table lived in
//! `syntax/parser.rs` and the two analysis readers could not reach it, so they
//! carried a weaker predicate instead (task `R1-IMPORT-TYPE-MODIFIER-SINGLE-SOURCE`).
//!
//! # Not the same table as the language server's caret `is_reserved_word`
//!
//! The caret side carries a **different, larger** table and the two must not be
//! merged. This table answers "can this word *be* an identifier?" and follows
//! the DevEco scanner, so every contextual keyword is absent: `let`, `yield`,
//! `interface`, `static`, `namespace`, `await`, … all bind fine
//! (`const { let } = x` and `let a = 1 let b = 2;` are probed as accepted).
//! The caret table answers "may this word be *navigated to*?" and therefore
//! adds those very words — a caret on `interface` or `static` must not offer
//! go-to-definition even though the lexer classifies the token as an
//! identifier. Two questions, two tables; folding either into the other
//! changes behaviour in one of the two places.

/// Whether `word` cannot be a binding identifier.
///
/// DevEco follows the TypeScript scanner table here: reserved keywords
/// (`return`, `const`, `if`, …) cannot name a shorthand binding, while
/// contextual keywords (`let`, `yield`, `async`, …) can (oracle probes
/// `const { return }`, `const { let }`, `let a = 1 let b = 2;`).
pub fn reserved_word(word: &str) -> bool {
    matches!(
        word,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
    )
}

/// The complement of [`reserved_word`], as a value: "this word can begin a
/// binding".
///
/// Callers that decide *whether a `type` keyword is an import clause's
/// modifier* pass this function by name
/// ([`crate::tree::import_type_modifier`]), so the decision's table is
/// visible at every call site instead of being reachable only from the parser.
pub fn can_start_binding(word: &str) -> bool {
    !reserved_word(word)
}

#[cfg(test)]
mod tests {
    use super::{can_start_binding, reserved_word};

    #[test]
    fn the_table_holds_the_dev_eco_reserved_words_and_no_contextual_one() {
        for word in [
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "debugger",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "export",
            "extends",
            "false",
            "finally",
            "for",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "new",
            "null",
            "return",
            "super",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "typeof",
            "var",
            "void",
            "while",
            "with",
        ] {
            assert!(reserved_word(word), "reserved: {word}");
            assert!(!can_start_binding(word), "cannot start a binding: {word}");
        }
        // Contextual keywords are absent from *this* table on purpose: they do
        // bind, and the caret side's larger table is what refuses to navigate
        // to them (see the module docs).
        for word in [
            "let",
            "yield",
            "await",
            "interface",
            "static",
            "namespace",
            "type",
            "as",
            "from",
            "get",
            "set",
            "async",
            "x",
        ] {
            assert!(!reserved_word(word), "contextual, binds: {word}");
            assert!(can_start_binding(word), "can start a binding: {word}");
        }
    }
}
