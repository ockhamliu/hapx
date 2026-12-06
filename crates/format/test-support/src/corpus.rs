//! The committed corpus: manifest parsing, golden validation and summary.
//!
//! Every case owns three byte-exact files and one manifest row:
//!
//! * `input.<ext>` — the sample handed to the oracle and to a backend;
//! * `oracle.<ext>` — what DevEco's formatter wrote for that input;
//! * `expected.<ext>` — what hapx must write, which is either the oracle output
//!   (`exact`) or a deliberately safer target (`safety-divergence`) or the
//!   unchanged input (`unsupported`, fail-closed).
//!
//! The classification describes the relationship between `oracle` and
//! `expected`, never a guess: the hermetic test enforces `oracle == expected`
//! for `exact` and `oracle != expected` for the two divergence classes. A case
//! may not carry an unknown classification, an exception may not omit its
//! reason, and a file whose SHA-256 does not match the manifest fails
//! the load.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::oracle::OracleIdentity;
use crate::sha256_hex;

/// The manifest file name inside a version directory.
pub const MANIFEST_FILE: &str = "manifest.tsv";
/// The provenance file name inside a version directory.
pub const ORACLE_FILE: &str = "oracle.tsv";
/// The only DevEco build this corpus currently records.
pub const DEFAULT_VERSION: &str = "26.0.0.851";

/// The exact manifest header, in column order.
const HEADER: [&str; 15] = [
    "id",
    "language",
    "category",
    "classification",
    "tags",
    "input",
    "oracle",
    "expected",
    "input_sha256",
    "oracle_sha256",
    "expected_sha256",
    "ide_build",
    "args",
    "issue",
    "reason",
];

/// A file type the corpus covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Language {
    /// `.ets` and `.d.ets`.
    Arkts,
    /// `.ts`.
    TypeScript,
    /// `.js`.
    JavaScript,
    /// `.json`.
    Json,
    /// `.json5`.
    Json5,
    /// `.xml`.
    Xml,
}

impl Language {
    /// Every language in stable report order.
    pub const ALL: [Language; 6] = [
        Language::Arkts,
        Language::TypeScript,
        Language::JavaScript,
        Language::Json,
        Language::Json5,
        Language::Xml,
    ];

    /// The manifest spelling.
    pub fn name(self) -> &'static str {
        match self {
            Language::Arkts => "arkts",
            Language::TypeScript => "typescript",
            Language::JavaScript => "javascript",
            Language::Json => "json",
            Language::Json5 => "json5",
            Language::Xml => "xml",
        }
    }

    /// Parse the manifest spelling, rejecting anything else.
    pub fn parse(value: &str) -> Result<Language, String> {
        Language::ALL
            .into_iter()
            .find(|language| language.name() == value)
            .ok_or_else(|| {
                format!(
                    "unknown language {value:?}; expected one of {}",
                    Language::ALL.map(Language::name).join(", ")
                )
            })
    }

    /// Tags this language must include so the issue's structural checklist is
    /// machine-checked rather than prose-only.
    fn required_tags(self) -> &'static [&'static str] {
        match self {
            Language::Arkts => &[
                "decorator",
                "declaration",
                "control-flow",
                "object-array",
                "type",
                "comments",
                "long-line",
                "arkui-component",
                "attribute-chain",
            ],
            Language::TypeScript => &["declaration"],
            Language::JavaScript => &["declaration"],
            Language::Json => &["object-array", "array-wrapping"],
            Language::Json5 => &["comments", "trailing-comma", "single-quote", "hex"],
            Language::Xml => &[
                "declaration",
                "element-only",
                "mixed-content",
                "cdata",
                "comment",
                "entity",
            ],
        }
    }
}

/// The intent of a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    /// A representative, valid document.
    Success,
    /// Empty, Unicode, CRLF, BOM, deep, long or otherwise boundary input.
    Boundary,
    /// Invalid input that must not produce a destructive candidate.
    Malformed,
    /// A valid input whose safety contract differs from the oracle's output.
    Safety,
}

impl Category {
    /// The manifest spelling.
    pub fn name(self) -> &'static str {
        match self {
            Category::Success => "success",
            Category::Boundary => "boundary",
            Category::Malformed => "malformed",
            Category::Safety => "safety",
        }
    }

    /// Parse the manifest spelling, rejecting anything else.
    pub fn parse(value: &str) -> Result<Category, String> {
        match value {
            "success" => Ok(Category::Success),
            "boundary" => Ok(Category::Boundary),
            "malformed" => Ok(Category::Malformed),
            "safety" => Ok(Category::Safety),
            other => Err(format!(
                "unknown category {other:?}; expected success, boundary, malformed or safety"
            )),
        }
    }
}

/// How the committed `expected` bytes relate to the recorded oracle output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Classification {
    /// `expected` is byte-identical to the oracle output: the factory default
    /// is adopted verbatim.
    Exact,
    /// `expected` deliberately differs because adopting the oracle output
    /// would violate hapx's lossless/safety contract; a reason is mandatory.
    SafetyDivergence,
    /// `expected` deliberately differs because the oracle behaviour belongs to
    /// a different IDE build; a reason is mandatory.
    VersionDivergence,
    /// No formatter target is claimed for this input; `expected` is the
    /// fail-closed bytes (identical to `input`) and a backend may format it or
    /// refuse it. A reason is mandatory.
    Unsupported,
}

impl Classification {
    /// The manifest spelling.
    pub fn name(self) -> &'static str {
        match self {
            Classification::Exact => "exact",
            Classification::SafetyDivergence => "safety-divergence",
            Classification::VersionDivergence => "version-divergence",
            Classification::Unsupported => "unsupported",
        }
    }

    /// Parse the manifest spelling, rejecting anything else.
    pub fn parse(value: &str) -> Result<Classification, String> {
        match value {
            "exact" => Ok(Classification::Exact),
            "safety-divergence" => Ok(Classification::SafetyDivergence),
            "version-divergence" => Ok(Classification::VersionDivergence),
            "unsupported" => Ok(Classification::Unsupported),
            other => Err(format!(
                "unknown classification {other:?}; expected exact, safety-divergence, \
                 version-divergence or unsupported"
            )),
        }
    }

    /// Whether this class requires a reason.
    pub fn is_exception(self) -> bool {
        self != Classification::Exact
    }
}

/// One corpus case, with absolute paths and the manifest's recorded digests.
#[derive(Debug, Clone)]
pub struct Case {
    /// Stable locator, also the case directory path below `cases/`.
    pub id: String,
    /// File type.
    pub language: Language,
    /// Sample intent.
    pub category: Category,
    /// Relationship between `oracle` and `expected`.
    pub classification: Classification,
    /// Structural tags used by the coverage check.
    pub tags: Vec<String>,
    /// The sample handed to the oracle and to a backend.
    pub input: PathBuf,
    /// The recorded DevEco output.
    pub oracle: PathBuf,
    /// The target hapx backend output.
    pub expected: PathBuf,
    /// SHA-256 of `input`, lowercase hex.
    pub input_sha256: String,
    /// SHA-256 of `oracle`, lowercase hex.
    pub oracle_sha256: String,
    /// SHA-256 of `expected`, lowercase hex.
    pub expected_sha256: String,
    /// The IDE build recorded in this row, e.g. `26.0.0.851 (DS-...)`.
    pub ide_build: String,
    /// The invocation arguments recorded in this row.
    pub args: String,
    /// Legacy issue column. Public manifests carry `None` (`-`).
    pub issue: Option<u32>,
    /// The mandatory explanation for a non-exact class.
    pub reason: Option<String>,
}

/// A loaded and validated version directory.
#[derive(Debug, Clone)]
pub struct Corpus {
    root: PathBuf,
    identity: OracleIdentity,
    cases: Vec<Case>,
}

/// Per-language manifest counts, printed by the hermetic test and the PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageSummary {
    /// The language these counts belong to.
    pub language: Language,
    /// Total cases.
    pub cases: usize,
    /// `exact` classifications.
    pub exact: usize,
    /// `safety-divergence` classifications.
    pub safety: usize,
    /// `version-divergence` classifications.
    pub version: usize,
    /// `unsupported` classifications.
    pub unsupported: usize,
    /// `success` category cases.
    pub success: usize,
    /// `boundary` category cases.
    pub boundary: usize,
    /// `malformed` category cases.
    pub malformed: usize,
    /// `safety` category cases.
    pub safety_category: usize,
}

impl LanguageSummary {
    /// One human-readable line.
    pub fn render(&self) -> String {
        format!(
            "{}: {} cases ({} exact, {} safety-divergence, {} version-divergence, {} unsupported); \
             success {}, boundary {}, malformed {}, safety {}",
            self.language.name(),
            self.cases,
            self.exact,
            self.safety,
            self.version,
            self.unsupported,
            self.success,
            self.boundary,
            self.malformed,
            self.safety_category
        )
    }
}

impl Corpus {
    /// The default root for this checkout: the version directory recorded by
    /// [`DEFAULT_VERSION`].
    pub fn default_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures/deveco")
            .join(DEFAULT_VERSION)
    }

    /// Load [`default_root`](Self::default_root).
    pub fn load_default() -> Result<Corpus, String> {
        Corpus::load(Corpus::default_root())
    }

    /// Load a version directory from its `oracle.tsv` and `manifest.tsv`.
    ///
    /// This validates every manifest row, every golden digest, all exception
    /// reasons, the required language/category/tag coverage and that no
    /// unreferenced file hides below `cases/`.
    pub fn load(root: impl AsRef<Path>) -> Result<Corpus, String> {
        let root = fs::canonicalize(root.as_ref())
            .map_err(|error| format!("corpus root {}: {error}", root.as_ref().display()))?;
        let version = root
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| format!("corpus root {} has no version name", root.display()))?
            .to_owned();
        let identity = OracleIdentity::from_file(&root.join(ORACLE_FILE))?;
        if identity.product_version != version {
            return Err(format!(
                "corpus directory is {version:?} but {} records version {:?}",
                ORACLE_FILE, identity.product_version
            ));
        }
        let text = fs::read_to_string(root.join(MANIFEST_FILE))
            .map_err(|error| format!("read {MANIFEST_FILE} in {}: {error}", root.display()))?;
        let mut lines = text.lines();
        let header = lines
            .next()
            .ok_or_else(|| format!("{MANIFEST_FILE} is empty"))?;
        if header != HEADER.join("\t") {
            return Err(format!(
                "{MANIFEST_FILE} header is not the expected {} columns: {header:?}",
                HEADER.len()
            ));
        }
        let mut cases = Vec::new();
        for (index, line) in lines.enumerate() {
            if line.is_empty() {
                return Err(format!("{MANIFEST_FILE} line {} is empty", index + 2));
            }
            cases.push(parse_row(&root, line, index + 2)?);
        }
        let corpus = Corpus::from_cases(&root, identity, cases)?;
        corpus.validate_coverage()?;
        corpus.validate_no_orphans()?;
        Ok(corpus)
    }

    /// Build a corpus from already parsed cases, validating every row and file
    /// but not the global language/tag coverage or the orphan-file check.
    ///
    /// This is the seam used by harness tests that need one small fixture
    /// corpus; production loading uses [`Corpus::load`], which adds the global
    /// checks.
    pub fn from_cases(
        root: impl AsRef<Path>,
        identity: OracleIdentity,
        cases: Vec<Case>,
    ) -> Result<Corpus, String> {
        let root = fs::canonicalize(root.as_ref())
            .map_err(|error| format!("corpus root {}: {error}", root.as_ref().display()))?;
        if cases.is_empty() {
            return Err("corpus has no cases".to_owned());
        }
        let mut cases = cases;
        for case in &mut cases {
            for path in [&mut case.input, &mut case.oracle, &mut case.expected] {
                *path = fs::canonicalize(&*path).map_err(|error| {
                    format!("case {} file {}: {error}", case.id, path.display())
                })?;
            }
        }
        let corpus = Corpus {
            root,
            identity,
            cases,
        };
        corpus.validate_cases()?;
        Ok(corpus)
    }

    /// The canonical version directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The recorded oracle identity.
    pub fn identity(&self) -> &OracleIdentity {
        &self.identity
    }

    /// The cases in manifest order.
    pub fn cases(&self) -> &[Case] {
        &self.cases
    }

    /// Mutable access for the opt-in updater, which rewrites oracle/expected
    /// files and their digests before calling [`save_manifest`](Self::save_manifest).
    pub fn cases_mut(&mut self) -> &mut [Case] {
        &mut self.cases
    }

    /// Per-language manifest counts in [`Language::ALL`] order.
    pub fn summary(&self) -> Vec<LanguageSummary> {
        Language::ALL
            .into_iter()
            .map(|language| {
                let cases = self
                    .cases
                    .iter()
                    .filter(|case| case.language == language)
                    .collect::<Vec<_>>();
                let count_class = |class: Classification| {
                    cases
                        .iter()
                        .filter(|case| case.classification == class)
                        .count()
                };
                let count_category = |category: Category| {
                    cases
                        .iter()
                        .filter(|case| case.category == category)
                        .count()
                };
                LanguageSummary {
                    language,
                    cases: cases.len(),
                    exact: count_class(Classification::Exact),
                    safety: count_class(Classification::SafetyDivergence),
                    version: count_class(Classification::VersionDivergence),
                    unsupported: count_class(Classification::Unsupported),
                    success: count_category(Category::Success),
                    boundary: count_category(Category::Boundary),
                    malformed: count_category(Category::Malformed),
                    safety_category: count_category(Category::Safety),
                }
            })
            .collect()
    }

    /// Rewrite `manifest.tsv` from the in-memory cases, atomically.
    ///
    /// The updater calls this after replacing an oracle (and, for an exact
    /// case, the expected file) so the recorded digests never drift from the
    /// bytes on disk.
    pub fn save_manifest(&self) -> Result<(), String> {
        let mut text = String::new();
        text.push_str(&HEADER.join("\t"));
        text.push('\n');
        for case in &self.cases {
            let row = [
                case.id.clone(),
                case.language.name().to_owned(),
                case.category.name().to_owned(),
                case.classification.name().to_owned(),
                case.tags.join(","),
                self.relative(&case.input)?,
                self.relative(&case.oracle)?,
                self.relative(&case.expected)?,
                case.input_sha256.clone(),
                case.oracle_sha256.clone(),
                case.expected_sha256.clone(),
                case.ide_build.clone(),
                case.args.clone(),
                case.issue
                    .map_or_else(|| "-".to_owned(), |issue| format!("#{issue}")),
                case.reason.clone().unwrap_or_else(|| "-".to_owned()),
            ];
            text.push_str(&row.join("\t"));
            text.push('\n');
        }
        let path = self.root.join(MANIFEST_FILE);
        let temporary = self.root.join(format!("{MANIFEST_FILE}.tmp"));
        fs::write(&temporary, text)
            .map_err(|error| format!("write {}: {error}", temporary.display()))?;
        fs::rename(&temporary, &path)
            .map_err(|error| format!("replace {}: {error}", path.display()))?;
        Ok(())
    }

    fn relative(&self, path: &Path) -> Result<String, String> {
        path.strip_prefix(&self.root)
            .map(|relative| relative.to_string_lossy().into_owned())
            .map_err(|_| {
                format!(
                    "{} is not below corpus root {}",
                    path.display(),
                    self.root.display()
                )
            })
    }

    fn validate_cases(&self) -> Result<(), String> {
        let mut ids = BTreeSet::new();
        let mut files = BTreeSet::new();
        for case in &self.cases {
            if !ids.insert(case.id.clone()) {
                return Err(format!("duplicate case id {:?}", case.id));
            }
            validate_id(case)?;
            for path in [&case.input, &case.oracle, &case.expected] {
                if !path.starts_with(&self.root) {
                    return Err(format!(
                        "case {} file {} is outside corpus root {}",
                        case.id,
                        path.display(),
                        self.root.display()
                    ));
                }
                let relative = path
                    .strip_prefix(&self.root)
                    .map_err(|_| format!("case {} path has no relative form", case.id))?
                    .to_string_lossy()
                    .into_owned();
                if !files.insert(relative) {
                    return Err(format!(
                        "case {} reuses another case's file {}",
                        case.id,
                        path.display()
                    ));
                }
            }
            validate_case(self, case)?;
        }
        Ok(())
    }

    fn validate_coverage(&self) -> Result<(), String> {
        for language in Language::ALL {
            let cases = self
                .cases
                .iter()
                .filter(|case| case.language == language)
                .collect::<Vec<_>>();
            if cases.is_empty() {
                return Err(format!("corpus has no {} cases", language.name()));
            }
            for category in [Category::Success, Category::Boundary] {
                if !cases.iter().any(|case| case.category == category) {
                    return Err(format!(
                        "{} has no {} case",
                        language.name(),
                        category.name()
                    ));
                }
            }
            if !cases
                .iter()
                .any(|case| matches!(case.category, Category::Malformed | Category::Safety))
            {
                return Err(format!(
                    "{} has no malformed or safety case",
                    language.name()
                ));
            }
            for tag in language.required_tags() {
                if !cases
                    .iter()
                    .any(|case| case.tags.iter().any(|candidate| candidate == tag))
                {
                    return Err(format!("{} has no case tagged {tag:?}", language.name()));
                }
            }
        }
        Ok(())
    }

    fn validate_no_orphans(&self) -> Result<(), String> {
        let cases_root = self.root.join("cases");
        let mut files = Vec::new();
        collect_files(&cases_root, &mut files)?;
        let referenced = self
            .cases
            .iter()
            .flat_map(|case| [&case.input, &case.oracle, &case.expected])
            .filter_map(|path| {
                path.strip_prefix(&self.root)
                    .ok()
                    .map(|relative| relative.to_string_lossy().into_owned())
            })
            .collect::<BTreeSet<_>>();
        for path in files {
            let relative = path
                .strip_prefix(&self.root)
                .map_err(|_| format!("{} is outside the corpus root", path.display()))?
                .to_string_lossy()
                .into_owned();
            if !referenced.contains(&relative) {
                return Err(format!(
                    "unreferenced file {relative} below cases/; manifest it or delete it"
                ));
            }
        }
        Ok(())
    }
}

fn parse_row(root: &Path, line: &str, line_number: usize) -> Result<Case, String> {
    let fields = line.split('\t').collect::<Vec<_>>();
    if fields.len() != HEADER.len() {
        return Err(format!(
            "{MANIFEST_FILE} line {line_number} has {} columns, expected {}",
            fields.len(),
            HEADER.len()
        ));
    }
    let field = |index: usize| fields[index];
    let id = field(0);
    if id.is_empty() {
        return Err(format!(
            "{MANIFEST_FILE} line {line_number} has an empty id"
        ));
    }
    let language = Language::parse(field(1))
        .map_err(|error| format!("case {id} at line {line_number}: {error}"))?;
    let category = Category::parse(field(2))
        .map_err(|error| format!("case {id} at line {line_number}: {error}"))?;
    let classification = Classification::parse(field(3))
        .map_err(|error| format!("case {id} at line {line_number}: {error}"))?;
    let tags = parse_tags(id, field(4))?;
    let input = resolve(root, id, field(5))?;
    let oracle = resolve(root, id, field(6))?;
    let expected = resolve(root, id, field(7))?;
    for (column, digest) in [(8, field(8)), (9, field(9)), (10, field(10))] {
        if !is_sha256(digest) {
            return Err(format!(
                "case {id}: column {} ({:?}) is not a lowercase SHA-256",
                HEADER[column],
                field(column)
            ));
        }
    }
    let ide_build = non_empty(id, HEADER[11], field(11))?;
    let args = non_empty(id, HEADER[12], field(12))?;
    let issue = parse_issue(id, field(13))?;
    let reason = parse_reason(id, field(14))?;
    Ok(Case {
        id: id.to_owned(),
        language,
        category,
        classification,
        tags,
        input,
        oracle,
        expected,
        input_sha256: field(8).to_owned(),
        oracle_sha256: field(9).to_owned(),
        expected_sha256: field(10).to_owned(),
        ide_build,
        args,
        issue,
        reason,
    })
}

fn parse_tags(id: &str, value: &str) -> Result<Vec<String>, String> {
    if value.is_empty() {
        return Err(format!("case {id} has no tags"));
    }
    let mut seen = BTreeSet::new();
    let mut tags = Vec::new();
    for tag in value.split(',') {
        if tag.is_empty() || tag.trim() != tag {
            return Err(format!("case {id} has an empty or padded tag in {value:?}"));
        }
        if !seen.insert(tag.to_owned()) {
            return Err(format!("case {id} repeats tag {tag:?}"));
        }
        tags.push(tag.to_owned());
    }
    Ok(tags)
}

fn parse_issue(id: &str, value: &str) -> Result<Option<u32>, String> {
    if value == "-" {
        return Ok(None);
    }
    Err(format!(
        "case {id}: issue {value:?} is not stored in the public corpus; use \"-\""
    ))
}

fn parse_reason(id: &str, value: &str) -> Result<Option<String>, String> {
    if value == "-" {
        return Ok(None);
    }
    if value.is_empty() {
        return Err(format!("case {id} has an empty reason"));
    }
    Ok(Some(value.to_owned()))
}

fn non_empty(id: &str, column: &str, value: &str) -> Result<String, String> {
    if value.is_empty() {
        Err(format!("case {id}: column {column} is empty"))
    } else {
        Ok(value.to_owned())
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn validate_id(case: &Case) -> Result<(), String> {
    let expected_prefix = format!("{}/", case.language.name());
    if !case.id.starts_with(&expected_prefix) {
        return Err(format!(
            "case id {:?} must start with {expected_prefix:?}",
            case.id
        ));
    }
    if case.id.split('/').any(|segment| {
        segment.is_empty()
            || !segment.chars().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || character == '_'
                    || character == '-'
            })
    }) {
        return Err(format!(
            "case id {:?} may contain only lowercase ASCII, digits, '-' and '/'",
            case.id
        ));
    }
    Ok(())
}

fn validate_case(corpus: &Corpus, case: &Case) -> Result<(), String> {
    if case.ide_build != corpus.identity.manifest_build() {
        return Err(format!(
            "case {} records IDE build {:?}, provenance records {:?}",
            case.id,
            case.ide_build,
            corpus.identity.manifest_build()
        ));
    }
    if case.args != corpus.identity.args {
        return Err(format!(
            "case {} records args {:?}, provenance records {:?}",
            case.id, case.args, corpus.identity.args
        ));
    }
    let input = verified_bytes(corpus, &case.input, &case.input_sha256, &case.id, "input")?;
    let oracle = verified_bytes(
        corpus,
        &case.oracle,
        &case.oracle_sha256,
        &case.id,
        "oracle",
    )?;
    let expected = verified_bytes(
        corpus,
        &case.expected,
        &case.expected_sha256,
        &case.id,
        "expected",
    )?;
    match case.classification {
        Classification::Exact => {
            if case.issue.is_some() || case.reason.is_some() {
                return Err(format!("case {} is exact but carries a reason", case.id));
            }
            if oracle != expected {
                return Err(format!(
                    "case {} is exact but oracle and expected differ ({} vs {} bytes)",
                    case.id,
                    oracle.len(),
                    expected.len()
                ));
            }
        }
        Classification::SafetyDivergence | Classification::VersionDivergence => {
            require_exception_metadata(case)?;
            if oracle == expected {
                return Err(format!(
                    "case {} is {} but oracle and expected are identical; classify it exact or \
                     supply the divergent target",
                    case.id,
                    case.classification.name()
                ));
            }
        }
        Classification::Unsupported => {
            require_exception_metadata(case)?;
            if expected != input {
                return Err(format!(
                    "case {} is unsupported, so expected must be the fail-closed input bytes",
                    case.id
                ));
            }
        }
    }
    Ok(())
}

fn require_exception_metadata(case: &Case) -> Result<(), String> {
    if case.reason.as_ref().is_none_or(String::is_empty) {
        return Err(format!(
            "case {} is {} but has no reason",
            case.id,
            case.classification.name()
        ));
    }
    Ok(())
}

fn verified_bytes(
    corpus: &Corpus,
    path: &Path,
    digest: &str,
    id: &str,
    what: &str,
) -> Result<Vec<u8>, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("case {id}: read {what} {}: {error}", path.display()))?;
    let actual = sha256_hex(&bytes);
    if actual != digest {
        return Err(format!(
            "case {id}: {what} {} has SHA-256 {actual}, manifest records {digest}",
            path.display()
        ));
    }
    if !path.starts_with(corpus.root()) {
        return Err(format!(
            "case {id}: {what} {} is outside the corpus",
            path.display()
        ));
    }
    Ok(bytes)
}

fn resolve(root: &Path, id: &str, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!(
            "case {id}: path {relative:?} must be a relative path without '..' or a root"
        ));
    }
    Ok(root.join(path))
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| format!("read directory {}: {error}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read directory {}: {error}", directory.display()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("stat {}: {error}", path.display()))?;
        if file_type.is_dir() {
            collect_files(&path, files)?;
        } else if file_type.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::OracleIdentity;

    fn identity(root: &Path) -> OracleIdentity {
        OracleIdentity {
            product_name: "DevEco Studio".to_owned(),
            product_version: "26.0.0.851".to_owned(),
            build_number: "261.23567.138.36.2600851".to_owned(),
            build_identity: "DS-261.23567.138.36.2600851".to_owned(),
            format_sh: root.join("format.sh"),
            format_sh_sha256: "0".repeat(64),
            args: "-allowDefaults".to_owned(),
        }
    }

    fn fixture(
        root: &Path,
        classification: Classification,
        input: &[u8],
        oracle: &[u8],
        expected: &[u8],
        issue: Option<u32>,
        reason: Option<&str>,
    ) -> Result<Corpus, String> {
        let case_root = root.join("cases/arkts/one");
        fs::create_dir_all(&case_root).expect("case directory");
        let input_path = case_root.join("input.ets");
        let oracle_path = case_root.join("oracle.ets");
        let expected_path = case_root.join("expected.ets");
        fs::write(&input_path, input).expect("input");
        fs::write(&oracle_path, oracle).expect("oracle");
        fs::write(&expected_path, expected).expect("expected");
        let identity = identity(root);
        let case = Case {
            id: "arkts/one".to_owned(),
            language: Language::Arkts,
            category: Category::Success,
            classification,
            tags: vec!["declaration".to_owned()],
            input: input_path,
            oracle: oracle_path,
            expected: expected_path,
            input_sha256: sha256_hex(input),
            oracle_sha256: sha256_hex(oracle),
            expected_sha256: sha256_hex(expected),
            ide_build: identity.manifest_build(),
            args: identity.args.clone(),
            issue,
            reason: reason.map(str::to_owned),
        };
        Corpus::from_cases(root, identity, vec![case])
    }

    #[test]
    fn an_exact_case_with_a_different_expected_byte_is_rejected() {
        let root = tempfile::tempdir().expect("root");
        let error = fixture(
            root.path(),
            Classification::Exact,
            b"input\n",
            b"oracle\n",
            b"other\n",
            None,
            None,
        )
        .expect_err("an exact case must compare equal");
        assert!(error.contains("oracle and expected differ"), "{error}");
    }

    #[test]
    fn a_divergence_without_a_reason_is_rejected() {
        let root = tempfile::tempdir().expect("root");
        fixture(
            root.path(),
            Classification::SafetyDivergence,
            b"safe\n",
            b"oracle\n",
            b"safe\n",
            None,
            Some("a reason"),
        )
        .expect("a divergence with a reason does not need a legacy issue link");

        let root = tempfile::tempdir().expect("root");
        let error = fixture(
            root.path(),
            Classification::SafetyDivergence,
            b"safe\n",
            b"oracle\n",
            b"safe\n",
            None,
            None,
        )
        .expect_err("a divergence needs a reason");
        assert!(error.contains("has no reason"), "{error}");
    }

    #[test]
    fn an_unsupported_case_must_expect_the_input() {
        let root = tempfile::tempdir().expect("root");
        let error = fixture(
            root.path(),
            Classification::Unsupported,
            b"input\n",
            b"oracle\n",
            b"formatted\n",
            None,
            Some("not claimed"),
        )
        .expect_err("unsupported must be fail-closed");
        assert!(
            error.contains("expected must be the fail-closed"),
            "{error}"
        );
    }

    #[test]
    fn a_digest_mismatch_is_rejected_before_the_corpus_loads() {
        let root = tempfile::tempdir().expect("root");
        let corpus = fixture(
            root.path(),
            Classification::Exact,
            b"input\n",
            b"oracle\n",
            b"oracle\n",
            None,
            None,
        )
        .expect("valid fixture");
        fs::write(&corpus.cases()[0].expected, b"changed after load\n").expect("tamper");
        let error = corpus
            .validate_cases()
            .expect_err("a tampered expected file must fail");
        assert!(error.contains("SHA-256"), "{error}");
    }

    #[test]
    fn an_exact_case_cannot_carry_exception_metadata() {
        let root = tempfile::tempdir().expect("root");
        let error = fixture(
            root.path(),
            Classification::Exact,
            b"input\n",
            b"oracle\n",
            b"oracle\n",
            None,
            Some("not exact"),
        )
        .expect_err("exact cases cannot carry metadata");
        assert!(error.contains("carries a reason"), "{error}");
    }

    #[test]
    fn an_unknown_manifest_classification_is_rejected() {
        let fields = [
            "arkts/one",
            "arkts",
            "success",
            "drifted",
            "declaration",
            "input.ets",
            "oracle.ets",
            "expected.ets",
            &"0".repeat(64),
            &"0".repeat(64),
            &"0".repeat(64),
            "26.0.0.851 (DS-261.23567.138.36.2600851)",
            "-allowDefaults",
            "-",
            "-",
        ];
        let error = parse_row(Path::new("."), &fields.join("\t"), 2)
            .expect_err("an unknown classification must fail");
        assert!(error.contains("unknown classification"), "{error}");
    }

    #[test]
    fn an_orphan_file_below_cases_is_rejected() {
        let root = tempfile::tempdir().expect("root");
        let corpus = fixture(
            root.path(),
            Classification::Exact,
            b"input\n",
            b"oracle\n",
            b"oracle\n",
            None,
            None,
        )
        .expect("valid fixture");
        fs::write(root.path().join("cases/arkts/one/orphan.ets"), b"extra").expect("orphan");
        let error = corpus
            .validate_no_orphans()
            .expect_err("an unreferenced file must fail");
        assert!(error.contains("unreferenced file"), "{error}");
    }
}
