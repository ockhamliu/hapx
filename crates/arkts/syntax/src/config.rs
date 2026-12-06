//! Explicit syntax inputs for the shared ArkTS/TypeScript/JavaScript parser.
//!
//! Grammar evolution is expressed as named capabilities rather than scattered
//! API-version comparisons. API levels are retained as an input so the
//! project layer can resolve a concrete feature set before parsing.

/// Base language grammar selected for a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageMode {
    ArkTs,
    TypeScript,
    JavaScript,
}

/// A grammar capability that can be enabled independently of an API level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxFeature {
    StructDeclaration,
    AnnotationDeclaration,
    ArkUiDsl,
}

impl SyntaxFeature {
    const fn mask(self) -> u64 {
        match self {
            SyntaxFeature::StructDeclaration => 1 << 0,
            SyntaxFeature::AnnotationDeclaration => 1 << 1,
            SyntaxFeature::ArkUiDsl => 1 << 2,
        }
    }
}

/// Compact, copyable collection of named syntax capabilities.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SyntaxFeatureSet(u64);

impl SyntaxFeatureSet {
    pub const NONE: Self = Self(0);
    pub const ARKTS_DEFAULT: Self = Self(
        SyntaxFeature::StructDeclaration.mask()
            | SyntaxFeature::AnnotationDeclaration.mask()
            | SyntaxFeature::ArkUiDsl.mask(),
    );

    pub const fn contains(self, feature: SyntaxFeature) -> bool {
        self.0 & feature.mask() != 0
    }

    /// Stable compact representation used by analysis input fingerprints.
    pub const fn bits(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn with(self, feature: SyntaxFeature) -> Self {
        Self(self.0 | feature.mask())
    }

    #[must_use]
    pub const fn without(self, feature: SyntaxFeature) -> Self {
        Self(self.0 & !feature.mask())
    }
}

/// All external inputs that are allowed to affect parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParseConfig {
    pub language_mode: LanguageMode,
    pub api_level: Option<u32>,
    pub features: SyntaxFeatureSet,
}

impl ParseConfig {
    pub const fn arkts() -> Self {
        Self {
            language_mode: LanguageMode::ArkTs,
            api_level: None,
            features: SyntaxFeatureSet::ARKTS_DEFAULT,
        }
    }

    pub const fn typescript() -> Self {
        Self {
            language_mode: LanguageMode::TypeScript,
            api_level: None,
            features: SyntaxFeatureSet::NONE,
        }
    }

    pub const fn javascript() -> Self {
        Self {
            language_mode: LanguageMode::JavaScript,
            api_level: None,
            features: SyntaxFeatureSet::NONE,
        }
    }

    #[must_use]
    pub const fn with_api_level(mut self, api_level: u32) -> Self {
        self.api_level = Some(api_level);
        self
    }

    #[must_use]
    pub const fn with_feature(mut self, feature: SyntaxFeature) -> Self {
        self.features = self.features.with(feature);
        self
    }

    #[must_use]
    pub const fn without_feature(mut self, feature: SyntaxFeature) -> Self {
        self.features = self.features.without(feature);
        self
    }

    pub const fn supports(self, feature: SyntaxFeature) -> bool {
        self.features.contains(feature)
    }
}

impl Default for ParseConfig {
    fn default() -> Self {
        Self::arkts()
    }
}
