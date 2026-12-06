//! The three writable configuration dialects and their authoritative semantic
//! parsers.
//!
//! JSON, JSON5 and JSONC share one lossless CST but do not share one
//! acceptance rule:
//!
//! * **JSON** is strict: comments, single-quoted strings, unquoted keys and
//!   trailing commas are rejected. `serde_json` is the authority.
//! * **JSON5** is the HarmonyOS `*.json5` grammar: bare keys, single quotes,
//!   comments, trailing commas, hexadecimal/`Infinity`/`NaN` numbers and
//!   leading signs. The `json5` crate is the authority (the repository rule).
//! * **JSONC** is JSON plus comments and trailing commas; single quotes,
//!   unquoted keys and non-JSON number spellings are rejected. Because no JSONC
//!   crate is in the workspace, the authority is `serde_json` applied to the
//!   source after the shared CST has blanked comments and trailing commas —
//!   a mechanical use of the one lexer, not a second grammar.

use std::path::Path;

use crate::syntax::{Cst, CstLimits, JsonTokenKind};

/// The dialect a formatter call is asked to write.
///
/// The language server's tolerant [`crate::ConfigDialect`] is deliberately
/// separate: it records only the spelling a path reports and keeps accepting
/// the JSON5 superset for both `.json` and `.json5`, which is what HarmonyOS
/// diagnostics need. Formatting, by contrast, must enforce the contract of the
/// file it is about to rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FormatDialect {
    /// Strict JSON (`.json`).
    Json,
    /// HarmonyOS JSON5 (`.json5`).
    Json5,
    /// JSON with comments and trailing commas (`.jsonc`).
    Jsonc,
}

impl FormatDialect {
    /// The dialect a path's extension names, when it names one.
    pub fn from_path(path: &Path) -> Option<FormatDialect> {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("json") => Some(FormatDialect::Json),
            Some("json5") => Some(FormatDialect::Json5),
            Some("jsonc") => Some(FormatDialect::Jsonc),
            _ => None,
        }
    }

    /// The stable lower-case spelling used in messages and tests.
    pub const fn name(self) -> &'static str {
        match self {
            FormatDialect::Json => "json",
            FormatDialect::Json5 => "json5",
            FormatDialect::Jsonc => "jsonc",
        }
    }

    /// Parse `text` with this dialect's authoritative semantic parser under
    /// the default configuration limits.
    ///
    /// This is the public form of the rule formatting enforces: a caller can
    /// check a document without invoking the formatter. The returned value is
    /// never serialised back to text by this crate.
    pub fn semantic_value(self, text: &str) -> Result<serde_json::Value, String> {
        self.semantic(text, &CstLimits::default())
    }

    /// Parse `text` with this dialect's authoritative semantic parser.
    ///
    /// This is the one entry every writable candidate must pass. It returns the
    /// semantic value so a caller can compare the original and the candidate;
    /// formatting itself never serialises the value back to text.
    pub(crate) fn semantic(
        self,
        text: &str,
        limits: &CstLimits,
    ) -> Result<serde_json::Value, String> {
        match self {
            FormatDialect::Json => {
                serde_json::from_str(text).map_err(|error| format!("not strict JSON: {error}"))
            }
            FormatDialect::Json5 => {
                json5::from_str(text).map_err(|error| format!("not JSON5: {error}"))
            }
            FormatDialect::Jsonc => {
                let masked = mask_jsonc(text, limits)?;
                serde_json::from_str(&masked)
                    .map_err(|error| format!("not JSONC after masking comments: {error}"))
            }
        }
    }
}

/// Blank comments and trailing commas from a JSONC document, leaving a strict
/// JSON text that `serde_json` can judge.
///
/// The substitution walks the shared CST's token stream: comments are replaced
/// with spaces (their line breaks are kept so error positions still refer to
/// the same line), and a comma whose next significant token is `}` or `]` is
/// replaced with a space. Every other byte — strings, escapes, numbers, keys —
/// passes through untouched, so the semantic parse still sees the user's own
/// spelling.
fn mask_jsonc(text: &str, limits: &CstLimits) -> Result<String, String> {
    let cst = Cst::parse_with_limits(text, limits);
    if let Some(degraded) = cst.degraded().first() {
        return Err(format!(
            "degraded while reading JSONC: {}",
            degraded.message()
        ));
    }
    if let Some(error) = cst.errors().first() {
        return Err(format!(
            "invalid JSONC structure at byte {}: {}",
            usize::from(error.range.start()),
            error.message
        ));
    }
    let tokens = cst.tokens();
    let mut next_significant = vec![None; tokens.len()];
    let mut next = None;
    for (index, token) in tokens.iter().enumerate().rev() {
        next_significant[index] = next;
        if !token.kind.is_trivia() {
            next = Some(token.kind);
        }
    }
    let mut masked = String::with_capacity(text.len());
    for (index, token) in tokens.iter().enumerate() {
        let spelling = &text[token.range];
        match token.kind {
            JsonTokenKind::Whitespace => masked.push_str(spelling),
            JsonTokenKind::Comment => {
                for character in spelling.chars() {
                    if character == '\n' || character == '\r' {
                        masked.push(character);
                    } else {
                        masked.push(' ');
                    }
                }
            }
            JsonTokenKind::Comma => {
                let trailing = matches!(
                    next_significant[index],
                    Some(JsonTokenKind::RBrace | JsonTokenKind::RBracket)
                );
                masked.push(if trailing { ' ' } else { ',' });
            }
            _ => masked.push_str(spelling),
        }
    }
    Ok(masked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> CstLimits {
        CstLimits::default()
    }

    #[test]
    fn strict_json_accepts_only_json() {
        assert!(
            FormatDialect::Json
                .semantic(r#"{"a": 1}"#, &limits())
                .is_ok()
        );
        for rejected in [
            r#"{"a": 1,}"#,
            r#"{a: 1}"#,
            r#"{'a': 1}"#,
            r#"{"a": 1 /* c */}"#,
            r#"{"a": NaN}"#,
            r#"{"a": 0x10}"#,
            r#"{"a": +1}"#,
        ] {
            assert!(
                FormatDialect::Json.semantic(rejected, &limits()).is_err(),
                "{rejected:?} must not be strict JSON"
            );
        }
    }

    #[test]
    fn json5_accepts_the_harmonyos_superset() {
        for accepted in [
            r#"{a: 'x',}"#,
            r#"{"a": 0xFF, /* c */ b: Infinity}"#,
            r#"{"a": .5, "b": +1, "c": NaN}"#,
        ] {
            assert!(
                FormatDialect::Json5.semantic(accepted, &limits()).is_ok(),
                "{accepted:?} must be JSON5"
            );
        }
    }

    #[test]
    fn jsonc_accepts_comments_and_trailing_commas_but_not_json5_shorthand() {
        for accepted in [
            r#"{"a": 1, // note
}"#,
            r#"{
  // header
  "a": [1, 2,],
}"#,
        ] {
            assert!(
                FormatDialect::Jsonc.semantic(accepted, &limits()).is_ok(),
                "{accepted:?} must be JSONC"
            );
        }
        for rejected in [
            r#"{a: 1}"#,
            r#"{'a': 1,}"#,
            r#"{"a": Infinity}"#,
            r#"{"a": 0x10}"#,
        ] {
            assert!(
                FormatDialect::Jsonc.semantic(rejected, &limits()).is_err(),
                "{rejected:?} must not be JSONC"
            );
        }
    }

    #[test]
    fn masking_preserves_the_value_and_the_line_count() {
        let text = "{\n  // comment\n  \"a\": 1,\n}";
        let masked = mask_jsonc(text, &limits()).expect("masked");
        assert_eq!(masked.lines().count(), text.lines().count());
        let value: serde_json::Value = serde_json::from_str(&masked).expect("strict json");
        let one: serde_json::Value = serde_json::from_str("1").expect("one");
        assert_eq!(value["a"], one);
    }
}
