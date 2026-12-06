//! Helpers shared by the integration tests.

use hapx_config::Cst;

/// The significant-token fingerprint: every non-trivia token and every comment
/// spelling, in source order, with a CRLF line comment's trailing `\r`
/// normalised as line-ending trivia. A byte-order mark is not part of the
/// grammar and is dropped before parsing.
pub fn fingerprint(text: &str) -> Vec<(String, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let cst = Cst::parse(text);
    cst.tokens()
        .iter()
        .filter(|token| {
            !token.kind.is_trivia() || token.kind == hapx_config::syntax::JsonTokenKind::Comment
        })
        .map(|token| {
            let mut spelling = &text[token.range];
            if token.kind == hapx_config::syntax::JsonTokenKind::Comment
                && spelling.starts_with("//")
            {
                spelling = spelling.strip_suffix('\r').unwrap_or(spelling);
            }
            (format!("{:?}", token.kind), spelling.to_owned())
        })
        .collect()
}
