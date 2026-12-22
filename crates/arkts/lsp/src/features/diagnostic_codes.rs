//! Syntax-error-kind → [`DiagnosticCode`] mapping and the UTF-16 code
//! contract tests for the syntax stage.
//!
//! Extracted from `features/diagnostics.rs` (gap plan §7 挂账) so the
//! kind→code table lives next to the code table it targets instead of inside
//! the pipeline module.

use crate::analysis::diagnostics::DiagnosticCode;
use crate::syntax::error::SyntaxErrorKind;

/// Map a syntax-stage error kind to its stable diagnostic code.
///
/// `UnexpectedToken` and any unclassified error (`None`) fall back to
/// 2001 so every lexer/parser error still surfaces.
pub fn code_for_kind(kind: Option<SyntaxErrorKind>) -> DiagnosticCode {
    match kind {
        Some(SyntaxErrorKind::LexInvalidCharacter) => DiagnosticCode::LexInvalidCharacter,
        Some(SyntaxErrorKind::LexUnterminatedString) => DiagnosticCode::LexUnterminatedString,
        Some(SyntaxErrorKind::LexUnterminatedTemplate) => DiagnosticCode::LexUnterminatedTemplate,
        Some(SyntaxErrorKind::LexInvalidNumber) => DiagnosticCode::LexInvalidNumber,
        Some(SyntaxErrorKind::LexUnterminatedComment) => DiagnosticCode::LexUnterminatedComment,
        Some(SyntaxErrorKind::LexDigitExpected) => DiagnosticCode::LexDigitExpected,
        Some(SyntaxErrorKind::LexCommaExpected) => DiagnosticCode::LexCommaExpected,
        Some(SyntaxErrorKind::LexTokenExpected) => DiagnosticCode::LexCommaExpected,
        Some(SyntaxErrorKind::LexHexDigitExpected) => DiagnosticCode::LexHexDigitExpected,
        Some(SyntaxErrorKind::LexBinaryDigitExpected) => DiagnosticCode::LexBinaryDigitExpected,
        Some(SyntaxErrorKind::LexOctalDigitExpected) => DiagnosticCode::LexOctalDigitExpected,
        Some(SyntaxErrorKind::LexNumericSeparatorNotAllowed) => {
            DiagnosticCode::LexNumericSeparatorNotAllowed
        }
        Some(SyntaxErrorKind::LexConsecutiveNumericSeparators) => {
            DiagnosticCode::LexConsecutiveNumericSeparators
        }
        Some(SyntaxErrorKind::LexUnicodeEscapeInvalid) => DiagnosticCode::LexUnicodeEscapeInvalid,
        Some(SyntaxErrorKind::LexUnicodeEscapeValueOutOfRange) => {
            DiagnosticCode::LexUnicodeEscapeValueOutOfRange
        }
        Some(SyntaxErrorKind::LexUnterminatedUnicodeEscape) => {
            DiagnosticCode::LexUnterminatedUnicodeEscape
        }
        Some(SyntaxErrorKind::IdentifierExpected) => DiagnosticCode::SyntaxIdentifierExpected,
        Some(SyntaxErrorKind::TypeExpected) => DiagnosticCode::SyntaxTypeExpected,
        Some(SyntaxErrorKind::ExpressionOrCommaExpected) => {
            DiagnosticCode::SyntaxExpressionOrCommaExpected
        }
        Some(SyntaxErrorKind::VariableDeclarationExpected) => {
            DiagnosticCode::SyntaxVariableDeclarationExpected
        }
        Some(SyntaxErrorKind::LexBigIntExponentialNotation) => {
            DiagnosticCode::LexBigIntExponentialNotation
        }
        Some(SyntaxErrorKind::LexBigIntMustBeInteger) => DiagnosticCode::LexBigIntMustBeInteger,
        Some(SyntaxErrorKind::MissingSemicolon) => DiagnosticCode::SyntaxMissingSemicolon,
        Some(SyntaxErrorKind::MissingBrace) => DiagnosticCode::SyntaxMissingBrace,
        // The reference's only TS 1144 condition: a function/method body that
        // does not open. It is its own kind at the parser site, so the mapping
        // stays kind-driven and the shared `MissingBrace` sites keep 2004.
        Some(SyntaxErrorKind::BraceOrSemicolonExpected) => {
            DiagnosticCode::SyntaxBraceOrSemicolonExpected
        }
        Some(SyntaxErrorKind::MissingParen) => DiagnosticCode::SyntaxMissingParen,
        Some(SyntaxErrorKind::MalformedImport) => DiagnosticCode::SyntaxMalformedImport,
        Some(SyntaxErrorKind::MalformedExport) => DiagnosticCode::SyntaxMalformedExport,
        Some(SyntaxErrorKind::UnexpectedEof) => DiagnosticCode::SyntaxUnexpectedEof,
        Some(SyntaxErrorKind::NestingTooDeep) => DiagnosticCode::SyntaxNestingTooDeep,
        Some(SyntaxErrorKind::DeclarationExpected) => DiagnosticCode::SyntaxDeclarationExpected,
        Some(SyntaxErrorKind::CatchFinallyExpected) => DiagnosticCode::SyntaxCatchFinallyExpected,
        Some(SyntaxErrorKind::ExpressionExpected) => DiagnosticCode::SyntaxExpressionExpected,
        Some(SyntaxErrorKind::ClassMemberExpected) => DiagnosticCode::SyntaxClassMemberExpected,
        Some(SyntaxErrorKind::PropertyOrSignatureExpected) => {
            DiagnosticCode::SyntaxPropertyOrSignatureExpected
        }
        Some(SyntaxErrorKind::InstantiationExpressionPropertyAccess) => {
            DiagnosticCode::SyntaxInstantiationExpressionPropertyAccess
        }
        Some(SyntaxErrorKind::EtsCharLiteralLength) => DiagnosticCode::SyntaxEtsCharLiteralLength,
        Some(SyntaxErrorKind::EtsPackageNotTopLevel) => DiagnosticCode::SyntaxEtsPackageNotTopLevel,
        Some(SyntaxErrorKind::EtsPackagePrefixed) => DiagnosticCode::SyntaxEtsPackagePrefixed,
        Some(SyntaxErrorKind::EtsEnumUnderlyingType) => DiagnosticCode::SyntaxEtsEnumUnderlyingType,
        Some(SyntaxErrorKind::EtsEnumMemberInitializerRequired) => {
            DiagnosticCode::SyntaxEtsEnumMemberInitializerRequired
        }
        Some(SyntaxErrorKind::EtsModifierNotAllowed) => DiagnosticCode::SyntaxEtsModifierNotAllowed,
        Some(SyntaxErrorKind::EtsAnnotationWhitespace) => {
            DiagnosticCode::SyntaxEtsAnnotationWhitespace
        }
        Some(SyntaxErrorKind::EtsAnnotationNotTopLevel) => {
            DiagnosticCode::SyntaxEtsAnnotationNotTopLevel
        }
        Some(SyntaxErrorKind::EtsInvalidAnnotationValue) => {
            DiagnosticCode::SyntaxEtsInvalidAnnotationValue
        }
        Some(SyntaxErrorKind::EtsAnnotationArgumentInitializer) => {
            DiagnosticCode::SyntaxEtsAnnotationArgumentInitializer
        }
        Some(SyntaxErrorKind::EtsAnnotationSingleArgument) => {
            DiagnosticCode::SyntaxEtsAnnotationSingleArgument
        }
        Some(SyntaxErrorKind::EtsArrayDimensionRequired) => {
            DiagnosticCode::SyntaxEtsArrayDimensionRequired
        }
        // `UnexpectedToken` and any unclassified error fall back to 2001.
        Some(SyntaxErrorKind::UnexpectedToken) | None => DiagnosticCode::SyntaxUnexpectedToken,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::analysis::diagnostics::{Diagnostic, Severity};
    use crate::syntax::error::SyntaxError;
    use crate::text::TextRange;

    /// The TS-aligned syntax kinds introduced for the §7.1/§7.8 alignment
    /// carry the reference's numbers, not Rust-specific 2xxx placeholders.
    #[test]
    fn aligned_syntax_kinds_carry_ts_reference_numbers() {
        let aligned = [
            (SyntaxErrorKind::DeclarationExpected, 1128),
            (SyntaxErrorKind::ClassMemberExpected, 1068),
            (SyntaxErrorKind::PropertyOrSignatureExpected, 1131),
            (SyntaxErrorKind::InstantiationExpressionPropertyAccess, 1477),
            (SyntaxErrorKind::CatchFinallyExpected, 1472),
            (SyntaxErrorKind::ExpressionExpected, 1109),
            (SyntaxErrorKind::LexInvalidCharacter, 1127),
            (SyntaxErrorKind::IdentifierExpected, 1003),
            (SyntaxErrorKind::TypeExpected, 1110),
            (SyntaxErrorKind::ExpressionOrCommaExpected, 1137),
            (SyntaxErrorKind::VariableDeclarationExpected, 1134),
            // The reference's `or_expected` (TS 1144) is the body-open site's
            // own kind; the shared `MissingBrace` above keeps its Rust-specific
            // 2004 for the TS 1005 missing-`{`/missing-`}` conditions.
            (SyntaxErrorKind::BraceOrSemicolonExpected, 1144),
        ];
        for (kind, number) in aligned {
            assert_eq!(
                code_for_kind(Some(kind)).number(),
                number,
                "kind {kind:?} must map to TS {number}"
            );
        }
    }

    #[test]
    fn lexical_kinds_map_to_lexical_codes() {
        let errors = [
            (
                SyntaxErrorKind::LexInvalidCharacter,
                DiagnosticCode::LexInvalidCharacter,
            ),
            (
                SyntaxErrorKind::LexUnterminatedString,
                DiagnosticCode::LexUnterminatedString,
            ),
            (
                SyntaxErrorKind::LexUnterminatedTemplate,
                DiagnosticCode::LexUnterminatedTemplate,
            ),
            (
                SyntaxErrorKind::LexInvalidNumber,
                DiagnosticCode::LexInvalidNumber,
            ),
            (
                SyntaxErrorKind::LexUnterminatedComment,
                DiagnosticCode::LexUnterminatedComment,
            ),
            (
                SyntaxErrorKind::LexDigitExpected,
                DiagnosticCode::LexDigitExpected,
            ),
            (
                SyntaxErrorKind::LexCommaExpected,
                DiagnosticCode::LexCommaExpected,
            ),
            (
                SyntaxErrorKind::LexHexDigitExpected,
                DiagnosticCode::LexHexDigitExpected,
            ),
            (
                SyntaxErrorKind::LexBinaryDigitExpected,
                DiagnosticCode::LexBinaryDigitExpected,
            ),
            (
                SyntaxErrorKind::LexOctalDigitExpected,
                DiagnosticCode::LexOctalDigitExpected,
            ),
            (
                SyntaxErrorKind::LexTokenExpected,
                DiagnosticCode::LexCommaExpected,
            ),
            (
                SyntaxErrorKind::LexNumericSeparatorNotAllowed,
                DiagnosticCode::LexNumericSeparatorNotAllowed,
            ),
            (
                SyntaxErrorKind::LexConsecutiveNumericSeparators,
                DiagnosticCode::LexConsecutiveNumericSeparators,
            ),
            (
                SyntaxErrorKind::LexUnicodeEscapeInvalid,
                DiagnosticCode::LexUnicodeEscapeInvalid,
            ),
            (
                SyntaxErrorKind::LexUnicodeEscapeValueOutOfRange,
                DiagnosticCode::LexUnicodeEscapeValueOutOfRange,
            ),
            (
                SyntaxErrorKind::LexUnterminatedUnicodeEscape,
                DiagnosticCode::LexUnterminatedUnicodeEscape,
            ),
            (
                SyntaxErrorKind::LexBigIntExponentialNotation,
                DiagnosticCode::LexBigIntExponentialNotation,
            ),
            (
                SyntaxErrorKind::LexBigIntMustBeInteger,
                DiagnosticCode::LexBigIntMustBeInteger,
            ),
        ]
        .map(|(kind, code)| {
            (
                SyntaxError::with_kind(TextRange::new(0u32.into(), 1u32.into()), kind, "x"),
                code,
            )
        });
        let diagnostics: Vec<Diagnostic> = {
            let syntax_errors: Vec<SyntaxError> =
                errors.iter().map(|(error, _)| error.clone()).collect();
            crate::features::diagnostics::stages::syntax_diagnostics(&syntax_errors)
        };
        for ((_, expected), diagnostic) in errors.iter().zip(&diagnostics) {
            assert_eq!(diagnostic.code, *expected);
            assert_eq!(diagnostic.severity, Severity::Error);
        }
    }

    #[test]
    fn syntax_kinds_map_to_syntax_codes() {
        let errors = [
            (
                SyntaxErrorKind::MissingSemicolon,
                DiagnosticCode::SyntaxMissingSemicolon,
            ),
            (
                SyntaxErrorKind::MissingBrace,
                DiagnosticCode::SyntaxMissingBrace,
            ),
            (
                SyntaxErrorKind::BraceOrSemicolonExpected,
                DiagnosticCode::SyntaxBraceOrSemicolonExpected,
            ),
            (
                SyntaxErrorKind::MissingParen,
                DiagnosticCode::SyntaxMissingParen,
            ),
            (
                SyntaxErrorKind::MalformedImport,
                DiagnosticCode::SyntaxMalformedImport,
            ),
            (
                SyntaxErrorKind::MalformedExport,
                DiagnosticCode::SyntaxMalformedExport,
            ),
            (
                SyntaxErrorKind::UnexpectedEof,
                DiagnosticCode::SyntaxUnexpectedEof,
            ),
            (
                SyntaxErrorKind::DeclarationExpected,
                DiagnosticCode::SyntaxDeclarationExpected,
            ),
            (
                SyntaxErrorKind::CatchFinallyExpected,
                DiagnosticCode::SyntaxCatchFinallyExpected,
            ),
            (
                SyntaxErrorKind::VariableDeclarationExpected,
                DiagnosticCode::SyntaxVariableDeclarationExpected,
            ),
            (
                SyntaxErrorKind::ExpressionExpected,
                DiagnosticCode::SyntaxExpressionExpected,
            ),
            (
                SyntaxErrorKind::UnexpectedToken,
                DiagnosticCode::SyntaxUnexpectedToken,
            ),
        ]
        .map(|(kind, code)| {
            (
                SyntaxError::with_kind(TextRange::new(0u32.into(), 1u32.into()), kind, "x"),
                code,
            )
        });
        let diagnostics: Vec<Diagnostic> = {
            let syntax_errors: Vec<SyntaxError> =
                errors.iter().map(|(error, _)| error.clone()).collect();
            crate::features::diagnostics::stages::syntax_diagnostics(&syntax_errors)
        };
        for ((_, expected), diagnostic) in errors.iter().zip(&diagnostics) {
            assert_eq!(diagnostic.code, *expected);
            assert_eq!(diagnostic.severity, Severity::Error);
        }
    }

    #[test]
    fn unclassified_errors_map_to_unexpected_token() {
        let error = SyntaxError::new(TextRange::new(0u32.into(), 1u32.into()), "no kind");
        let diagnostics = crate::features::diagnostics::stages::syntax_diagnostics(&[error]);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, DiagnosticCode::SyntaxUnexpectedToken);
        assert_eq!(diagnostics[0].message, "no kind");
    }

    /// Static ETS syntax kinds keep their own stable numbers beside the other
    /// Rust-specific syntax codes; the static forms have no standard
    /// TypeScript code.
    #[test]
    fn static_ets_kinds_map_to_their_own_codes() {
        for (kind, number) in [
            (SyntaxErrorKind::EtsCharLiteralLength, 2009),
            (SyntaxErrorKind::EtsPackageNotTopLevel, 2010),
            (SyntaxErrorKind::EtsPackagePrefixed, 2014),
            (SyntaxErrorKind::EtsEnumUnderlyingType, 2011),
            (SyntaxErrorKind::EtsEnumMemberInitializerRequired, 2012),
            (SyntaxErrorKind::EtsModifierNotAllowed, 2013),
            (SyntaxErrorKind::EtsAnnotationWhitespace, 2015),
            (SyntaxErrorKind::EtsAnnotationNotTopLevel, 2016),
            (SyntaxErrorKind::EtsInvalidAnnotationValue, 2017),
            (SyntaxErrorKind::EtsAnnotationArgumentInitializer, 2018),
            (SyntaxErrorKind::EtsAnnotationSingleArgument, 2019),
            (SyntaxErrorKind::EtsArrayDimensionRequired, 2020),
        ] {
            let code = code_for_kind(Some(kind));
            assert_eq!(code.number(), number, "kind {kind:?}");
            assert_ne!(code, DiagnosticCode::SyntaxUnexpectedToken);
        }
    }
}
