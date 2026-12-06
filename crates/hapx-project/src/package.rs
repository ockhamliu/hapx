//! Package identity, the ohpm install layout, and package entry selection.
//!
//! Everything here is a **pure function of plain values**: directory-entry
//! names, an optional parsed `oh-package.json5`, and an injected
//! "does this file exist" predicate. No filesystem call happens in this module,
//! so the language server keeps its single IO seam
//! ([`crate::layout`]'s siblings do the same for source roots), and the CLI can
//! use the same rules without an analysis database.
//!
//! # Why identity is separate from visibility
//!
//! A package **entity** is one installed copy: a name, the version that copy
//! actually is, and the directory holding it. Two modules may install `dayjs` at
//! different versions — two entities with one name. Module visibility (which
//! entity a module may import) is *not* a property of the entity and this module
//! deliberately does not model it: a flat `name -> directory` map
//! for the whole project would conflate "which version is this?" with "which
//! copy may module B import?".
//!
//! # The layout grammar (evidence: DevEco 26.0.0.851)
//!
//! A real ohpm install under a module or project root is:
//!
//! ```text
//! oh_modules/
//!   .ohpm/                                  the store (hidden, never a package)
//!     dayjs@1.11.13/oh_modules/dayjs/       unscoped container
//!     @ohos+hypium@1.0.25/oh_modules/@ohos/hypium/   scoped container
//!   dayjs -> .ohpm/dayjs@1.11.13/oh_modules/dayjs    the link a module sees
//!   @ohos/hypium -> ...
//!   default/dup/                            the optional `default` variant root
//! ```
//!
//! Both separators are grammar: the historical `pkg+1.0.0` and the current
//! `pkg@1.0.0` (and `@scope+name@1.0.0`). The grammar functions below classify
//! one directory-entry name and derive the version a container spells, so the
//! resolvers in `arkts-lsp` and any future consumer agree on what
//! `@ohos+hypium@1.0.25` means.

use std::path::{Path, PathBuf};

pub use crate::manifest::parse_package_entry_fields as parse_package_entry_manifest;

/// The hidden ohpm store directory (`.ohpm`), never a package container.
pub const OHPM_STORE_DIR: &str = ".ohpm";
/// The install root every ohpm layout uses for one module (or the project).
pub const OH_MODULES_DIR: &str = "oh_modules";
/// The optional variant root a module may hold: `oh_modules/default`.
pub const DEFAULT_OH_MODULES_DIR: &str = "default";

/// Candidate suffixes tried for a declared entry (`types`, `main`), in order.
///
/// The same ladder a relative import uses inside a package, so a declared
/// entry without its extension resolves exactly like an import of it would.
pub const ENTRY_SUFFIXES: &[&str] = &[".ets", ".ts", ".d.ets", ".d.ts"];

/// Directory-index names tried when no declared entry resolves, in order.
pub const ENTRY_INDEX_NAMES: &[&str] = &["index.ets", "index.ts", "index.d.ets", "index.d.ts"];

/// The logical identity of a package: its name and resolved version.
///
/// Two installs of the same name at the same version share a key but not an
/// entity ([`PackageEntityId`] adds the directory) — the key is what a future
/// cross-project cache can share.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageKey {
    pub name: String,
    pub version: Option<String>,
}

impl PackageKey {
    pub fn new(name: impl Into<String>, version: Option<String>) -> PackageKey {
        PackageKey {
            name: name.into(),
            version,
        }
    }
}

/// One **installed** package copy: its name, its version (when known), and the
/// directory that holds it.
///
/// The directory is the entity's identity within one project, exactly as the
/// name was the pre- key: two modules' copies differ here even when the
/// name and version agree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageEntityId {
    pub name: String,
    pub version: Option<String>,
    pub install_dir: PathBuf,
}

impl PackageEntityId {
    pub fn new(name: impl Into<String>, version: Option<String>, install_dir: PathBuf) -> Self {
        PackageEntityId {
            name: name.into(),
            version,
            install_dir,
        }
    }

    /// The entity of one installed directory whose version the caller already
    /// knows (a lock file, the package's own manifest).
    ///
    /// The version spelled by a `+`/`@` container on the path wins over the
    /// caller's value: the container **is** the installation, and a manifest
    /// that disagrees with the directory it was copied into would otherwise
    /// make the entity claim a copy that is not there.
    pub fn of_install(name: &str, install_dir: PathBuf, fallback: Option<String>) -> Self {
        let version = version_in_path(&install_dir, name).or(fallback);
        PackageEntityId {
            name: name.to_string(),
            version,
            install_dir,
        }
    }

    pub fn key(&self) -> PackageKey {
        PackageKey {
            name: self.name.clone(),
            version: self.version.clone(),
        }
    }
}

/// How one directory entry of an `oh_modules` root is spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhpmEntry<'a> {
    /// A plain package directory (`dayjs`).
    Plain(&'a str),
    /// A scope container (`@ohos`), whose children are packages of that scope.
    Scope(&'a str),
    /// A versioned container (`dayjs@1.11.13`, `@ohos+hypium@1.0.25`): the
    /// package's base name and the version the spelling names (when it does).
    Container {
        base: &'a str,
        version: Option<&'a str>,
    },
}

/// Classify one `oh_modules` entry name.
///
/// `None` for the store and every other hidden entry: `.ohpm` holds the
/// packages, it is not one, and a dot-directory is never imported.
///
/// The two container spellings are recognised together because ohpm has used
/// both: `<base>+<version>` (the older layout the pre- scanner knew) and
/// `<base>@<version>` (the layout a DevEco 26 install writes). A scoped
/// container spells `<scope>+<name>@<version>`; its `base` is the scope, which
/// is what the scope-container walk needs.
pub fn classify_entry(name: &str) -> Option<OhpmEntry<'_>> {
    if name.is_empty() || name.starts_with('.') {
        return None;
    }
    if let Some((base, rest)) = name.split_once('+') {
        if base.is_empty() {
            return None;
        }
        // `@scope+name@version` carries the name-and-version tail; a plain
        // `pkg+version` carries just the version. The version is the last
        // `@`-separated segment of the tail, and only when the tail is
        // non-empty.
        let version = version_tail(rest);
        return Some(OhpmEntry::Container { base, version });
    }
    if name.starts_with('@') {
        // `@scope/name` is not a single directory entry; a scoped *container*
        // is `@scope` (no slash). A scoped package installed directly (the
        // `oh_modules/@scope/pkg` shape a hand-made tree may carry) is a scope
        // directory, handled by the caller as a scope container.
        return Some(OhpmEntry::Scope(name));
    }
    if let Some((base, rest)) = name.split_once('@') {
        if base.is_empty() {
            return None;
        }
        return Some(OhpmEntry::Container {
            base,
            version: Some(rest).filter(|version| !version.is_empty()),
        });
    }
    Some(OhpmEntry::Plain(name))
}

/// The version a `+`/`@` tail spells, when it spells one.
fn version_tail(tail: &str) -> Option<&str> {
    if tail.is_empty() {
        return None;
    }
    // `name@version` and bare `version` both end at the last `@`.
    match tail.rsplit_once('@') {
        Some((_name, version)) if !version.is_empty() => Some(version),
        Some(_) => None,
        None => Some(tail),
    }
}

/// The package name a container entry spells, when it spells one.
///
/// `dayjs@1.11.13` -> `dayjs`; `@ohos+hypium@1.0.25` -> `@ohos/hypium`. `None`
/// when the entry is not a container, or when the scoped tail carries no name
/// (a bare `@scope+1.0.0`, which names no package).
pub fn container_name(name: &str) -> Option<String> {
    match classify_entry(name)? {
        OhpmEntry::Container { base, .. } => {
            if base.starts_with('@') {
                let (_, tail) = name.split_once('+')?;
                let (child, _version) = tail.rsplit_once('@').unwrap_or((tail, ""));
                (!child.is_empty()).then(|| format!("{base}/{child}"))
            } else {
                Some(base.to_string())
            }
        }
        _ => None,
    }
}

/// Strip an ohpm `+`/`@` version suffix (`some-lib+1.0.0` -> `some-lib`,
/// `dayjs@1.11.13` -> `dayjs`).
pub fn strip_version(name: &str) -> &str {
    match classify_entry(name) {
        Some(OhpmEntry::Container { base, .. }) => base,
        _ => name,
    }
}

/// The version spelled by an **ancestor** directory component of `install_dir`
/// that installs the package `name`.
///
/// Walks from the package directory outwards, so the nearest container decides.
/// `pkg+1.0.0/oh_modules/pkg` matches on the `pkg+1.0.0` component even though
/// the package's own directory is plain, which is the shape ohpm actually
/// writes.
pub fn version_in_path(install_dir: &Path, name: &str) -> Option<String> {
    for component in install_dir.ancestors() {
        let Some(entry) = component.file_name().and_then(|part| part.to_str()) else {
            continue;
        };
        let Some(OhpmEntry::Container { base, version }) = classify_entry(entry) else {
            continue;
        };
        let Some(version) = version else {
            continue;
        };
        if container_names_package(entry, base, name) {
            return Some(version.to_string());
        }
    }
    None
}

/// Whether the container spelling `entry` installs the package `name`.
fn container_names_package(entry: &str, base: &str, name: &str) -> bool {
    if base == name {
        return true;
    }
    // Scoped containers spell `<scope>+<child>@<version>`, so the package name
    // is `base/child`.
    if base.starts_with('@')
        && let Some((_, tail)) = entry.split_once('+')
    {
        let (child, _) = tail.rsplit_once('@').unwrap_or((tail, ""));
        return !child.is_empty() && format!("{base}/{child}") == name;
    }
    false
}

/// Which rule selected an installed package's analysis entry.
///
/// The variant is part of the answer, not a debugging detail: a diagnostic or a
/// hover can say *why* a file was chosen, and a later precedence change needs no
/// model change. [`EntryRule::ModuleBarrel`] belongs to workspace-module
/// resolution (a module's `Index.ets` root barrel), not to an installed
/// package's manifest ladder, and is selected by the language server's
/// resolver, not by [`select_entry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryRule {
    /// The package's `oh-package.json5` `types` field.
    Types,
    /// The package's `oh-package.json5` `main` field.
    Main,
    /// The `index.<ext>` ladder inside the package directory.
    Index,
    /// A workspace module's capitalized barrel (`Index.ets`) at its root.
    ModuleBarrel,
}

/// The entry files an installed package exposes.
///
/// `analysis` is the file the language service parses; `runtime` is the file a
/// build would load, when the manifest declares a usable one and it is not the
/// analysis entry. Keeping both means the choice of `types` for analysis cannot
/// hide that a package *also* has a runtime `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEntry {
    pub analysis: PathBuf,
    pub runtime: Option<PathBuf>,
    pub rule: EntryRule,
}

/// Why an installed package has no analysis entry.
///
/// A package that is found but entryless is a fact a diagnostics layer must
/// report, not silence. This type is the fact; the mapping to a
/// diagnostic code stays in the language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryError {
    /// The package directory does not exist (declared but not installed).
    NotInstalled,
    /// The manifest is unreadable or not valid JSON5.
    Corrupt { detail: String },
    /// A declared entry names a path outside the package (`../x`, an absolute
    /// path, or one that normalizes out).
    EscapesPackage { field: &'static str, value: String },
    /// No declared entry and no index candidate exists.
    Missing,
}

/// The two manifest fields entry selection reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageEntryManifest {
    pub main: Option<String>,
    pub types: Option<String>,
}

/// Select the analysis entry of an installed package.
///
/// # Rule order
///
/// 1. `types` when it names an **existing, analyzable, in-package** file;
/// 2. `main` under the same checks;
/// 3. the [`ENTRY_INDEX_NAMES`] ladder.
///
/// A declared entry that escapes the package or names nothing existing is
/// recorded as the error the caller reports and the next rule still runs, so one
/// broken field does not erase a usable package. `is_file` is the caller's
/// observation (frozen input view, budgeted loader view, or a test map): this
/// function never touches the filesystem.
///
/// Analyzable means the file can be parsed as source or declarations
/// (`.ets`/`.ts`/`.d.ets`/`.d.ts`). A `main` that names only a runtime `.js`
/// file is kept as [`PackageEntry::runtime`] and does **not** become the
/// analysis entry — the oracle selects the index ladder for that shape — while
/// `types` may still name a declaration file.
pub fn select_entry(
    manifest: Option<&PackageEntryManifest>,
    dir: &Path,
    is_file: &dyn Fn(&Path) -> bool,
) -> Result<PackageEntry, EntryError> {
    let default_manifest = PackageEntryManifest::default();
    let manifest = manifest.unwrap_or(&default_manifest);
    let dir = crate::paths::normalize_lexically(dir);
    let declared = |value: &Option<String>| -> Option<String> {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let types_declared = declared(&manifest.types);
    let main_declared = declared(&manifest.main);

    // The runtime entry is hvigor's, not the analysis layer's: `main`, else
    // `types`, else `index.js`. It is kept **separate** from the analysis entry
    // so a `types`-first analysis choice never hides that a build loads
    // something else.
    let runtime = main_declared
        .as_deref()
        .and_then(|value| resolve_in_package(&dir, value, is_file))
        .or_else(|| {
            types_declared
                .as_deref()
                .and_then(|value| resolve_in_package(&dir, value, is_file))
        })
        .or_else(|| {
            let index_js = dir.join(INDEX_JS);
            is_file(&index_js).then_some(index_js)
        });

    // `types` is authoritative and strict (oracle, DevEco 26.0.0.851): when it
    // is declared and the file it names is missing, the package is unresolved —
    // there is no fallback to `main` or the index ladder.
    if let Some(value) = &types_declared {
        let target = crate::paths::normalize_lexically(&dir.join(value));
        // DevEco accepts a `types` that escapes the package; hapx clamps for
        // safety and reports it (documented divergence, ).
        if !target.starts_with(&dir) {
            return Err(EntryError::EscapesPackage {
                field: "types",
                value: value.clone(),
            });
        }
        let analysis = entry_candidates(&target)
            .into_iter()
            .find(|candidate| is_file(candidate))
            .ok_or(EntryError::Missing)?;
        return Ok(PackageEntry {
            runtime: runtime.filter(|runtime| runtime != &analysis),
            analysis,
            rule: EntryRule::Types,
        });
    }

    // Without `types`: a non-`.js` `main` is the analysis entry; a `.js` `main`
    // is deferred behind the index ladder, because it is a runtime bundle, not
    // source this layer analyses.
    let mut deferred: Option<PathBuf> = None;
    if let Some(value) = &main_declared {
        let target = crate::paths::normalize_lexically(&dir.join(value));
        if !target.starts_with(&dir) {
            return Err(EntryError::EscapesPackage {
                field: "main",
                value: value.clone(),
            });
        }
        // `main` may omit its extension (`./lib/entry`) or name a directory
        // (`./lib`), so the same candidate ladder a relative import uses
        // applies first — the long-standing behaviour this repository keeps.
        if let Some(file) = entry_candidates(&target)
            .into_iter()
            .find(|candidate| is_file(candidate))
        {
            if !is_javascript(&file) {
                return Ok(PackageEntry {
                    runtime: runtime.filter(|runtime| runtime != &file),
                    analysis: file,
                    rule: EntryRule::Main,
                });
            }
            deferred = Some(file);
        } else if let Some(index) = ENTRY_INDEX_NAMES
            .iter()
            .map(|name| target.join(name))
            .find(|candidate| is_file(candidate))
        {
            // A directory `main`: its own index is the entry.
            return Ok(PackageEntry {
                runtime: runtime.filter(|runtime| runtime != &index),
                analysis: index,
                rule: EntryRule::Index,
            });
        }
    }

    if let Some(index) = ENTRY_INDEX_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| is_file(candidate))
    {
        return Ok(PackageEntry {
            runtime: runtime.filter(|runtime| runtime != &index),
            analysis: index,
            rule: EntryRule::Index,
        });
    }

    if let Some(analysis) = deferred {
        return Ok(PackageEntry {
            runtime: runtime.filter(|runtime| runtime != &analysis),
            analysis,
            rule: EntryRule::Main,
        });
    }
    Err(EntryError::Missing)
}

/// The `index.js` runtime fallback hvigor uses when a manifest declares no
/// `main` and no `types`.
pub const INDEX_JS: &str = "index.js";

/// Whether a path is a JavaScript runtime bundle rather than analysable source.
pub fn is_javascript(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("js")
}

/// One declared entry value resolved to an existing file inside `dir`, with no
/// diagnostic (the strict `types` path reports its own error).
fn resolve_in_package(dir: &Path, value: &str, is_file: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let target = crate::paths::normalize_lexically(&dir.join(value));
    if !target.starts_with(dir) {
        return None;
    }
    entry_candidates(&target)
        .into_iter()
        .find(|candidate| is_file(candidate))
}

/// The candidate ladder for a declared entry: the exact path, then
/// [`ENTRY_SUFFIXES`].
fn entry_candidates(target: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![target.to_path_buf()];
    if target.extension().is_none() {
        for suffix in ENTRY_SUFFIXES {
            candidates.push(PathBuf::from(format!("{}{suffix}", target.display())));
        }
    }
    candidates
}

/// Whether a path is source or declaration text the analysis layer can parse.
pub fn is_analyzable(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    ENTRY_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix) && name.len() > suffix.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files<'a>(paths: &'a [&'a str]) -> impl Fn(&Path) -> bool + 'a {
        move |candidate: &Path| paths.iter().any(|path| Path::new(path) == candidate)
    }

    #[test]
    fn the_layout_grammar_understands_both_container_separators() {
        assert_eq!(classify_entry(".ohpm"), None);
        assert_eq!(classify_entry("dayjs"), Some(OhpmEntry::Plain("dayjs")));
        assert_eq!(classify_entry("@ohos"), Some(OhpmEntry::Scope("@ohos")));
        assert_eq!(
            classify_entry("dayjs@1.11.13"),
            Some(OhpmEntry::Container {
                base: "dayjs",
                version: Some("1.11.13")
            })
        );
        assert_eq!(
            classify_entry("dayjs+1.11.13"),
            Some(OhpmEntry::Container {
                base: "dayjs",
                version: Some("1.11.13")
            })
        );
        assert_eq!(
            classify_entry("@ohos+hypium@1.0.25"),
            Some(OhpmEntry::Container {
                base: "@ohos",
                version: Some("1.0.25")
            })
        );
        assert_eq!(
            container_name("@ohos+hypium@1.0.25"),
            Some("@ohos/hypium".into())
        );
        assert_eq!(container_name("dayjs@1.11.13"), Some("dayjs".into()));
        assert_eq!(strip_version("dayjs@1.11.13"), "dayjs");
        assert_eq!(strip_version("@ohos+hypium@1.0.25"), "@ohos");
    }

    #[test]
    fn an_entity_takes_its_version_from_the_container_that_installs_it() {
        let entity = PackageEntityId::of_install(
            "dayjs",
            PathBuf::from("/p/oh_modules/.ohpm/dayjs@1.11.13/oh_modules/dayjs"),
            Some("9.9.9".into()),
        );
        assert_eq!(entity.version.as_deref(), Some("1.11.13"));
        let scoped = PackageEntityId::of_install(
            "@ohos/hypium",
            PathBuf::from("/p/oh_modules/.ohpm/@ohos+hypium@1.0.25/oh_modules/@ohos/hypium"),
            None,
        );
        assert_eq!(scoped.version.as_deref(), Some("1.0.25"));
        let plain =
            PackageEntityId::of_install("local", PathBuf::from("/p/oh_modules/local"), None);
        assert_eq!(plain.version, None);
        assert_eq!(plain.key(), PackageKey::new("local", None));
    }

    #[test]
    fn types_is_authoritative_and_strict_over_a_usable_main() {
        let dir = Path::new("/p/oh_modules/t1");
        let manifest = PackageEntryManifest {
            main: Some("./main.ets".into()),
            types: Some("./types.d.ts".into()),
        };
        let entry = select_entry(
            Some(&manifest),
            dir,
            &files(&["/p/oh_modules/t1/main.ets", "/p/oh_modules/t1/types.d.ts"]),
        )
        .expect("a types entry");
        assert_eq!(entry.analysis, Path::new("/p/oh_modules/t1/types.d.ts"));
        assert_eq!(entry.rule, EntryRule::Types);
        // The runtime entry is hvigor's `main`, kept as a separate fact.
        assert_eq!(
            entry.runtime.as_deref(),
            Some(Path::new("/p/oh_modules/t1/main.ets"))
        );

        // A declared `types` that names nothing is **unresolved**: no fallback
        // to `main` or the index ladder (DevEco 26.0.0.851 evidence).
        assert_eq!(
            select_entry(
                Some(&manifest),
                dir,
                &files(&["/p/oh_modules/t1/main.ets", "/p/oh_modules/t1/index.ets"]),
            ),
            Err(EntryError::Missing)
        );
        // An empty `types` is the same as absent.
        let empty = PackageEntryManifest {
            main: Some("main.ets".into()),
            types: Some("  ".into()),
        };
        let entry = select_entry(Some(&empty), dir, &files(&["/p/oh_modules/t1/main.ets"]))
            .expect("an empty types is absent");
        assert_eq!(entry.rule, EntryRule::Main);
    }

    #[test]
    fn main_wins_when_it_is_not_javascript_and_a_javascript_main_is_deferred() {
        let dir = Path::new("/p/oh_modules/t1");
        let main_only = PackageEntryManifest {
            main: Some("main.ets".into()),
            types: None,
        };
        let entry = select_entry(
            Some(&main_only),
            dir,
            &files(&["/p/oh_modules/t1/main.ets"]),
        )
        .expect("a main entry");
        assert_eq!(entry.rule, EntryRule::Main);
        assert_eq!(entry.analysis, Path::new("/p/oh_modules/t1/main.ets"));

        // A `.js` main is a runtime bundle: the index ladder answers first.
        let javascript = PackageEntryManifest {
            main: Some("index.js".into()),
            types: None,
        };
        let entry = select_entry(
            Some(&javascript),
            dir,
            &files(&["/p/oh_modules/t1/index.js", "/p/oh_modules/t1/index.ets"]),
        )
        .expect("index ladder");
        assert_eq!(entry.rule, EntryRule::Index);
        assert_eq!(entry.analysis, Path::new("/p/oh_modules/t1/index.ets"));
        assert_eq!(
            entry.runtime.as_deref(),
            Some(Path::new("/p/oh_modules/t1/index.js"))
        );

        // With nothing analysable, the deferred `.js` main is the entry — the
        // reference's last resort, and the runtime file is what it names.
        let entry = select_entry(
            Some(&javascript),
            dir,
            &files(&["/p/oh_modules/t1/index.js"]),
        )
        .expect("deferred javascript main");
        assert_eq!(entry.rule, EntryRule::Main);
        assert_eq!(entry.analysis, Path::new("/p/oh_modules/t1/index.js"));
        assert_eq!(entry.runtime, None);
    }

    #[test]
    fn a_main_naming_a_directory_answers_that_directorys_index() {
        let dir = Path::new("/p/oh_modules/t1");
        let manifest = PackageEntryManifest {
            main: Some("dist".into()),
            types: None,
        };
        let entry = select_entry(
            Some(&manifest),
            dir,
            &files(&["/p/oh_modules/t1/dist/index.d.ets"]),
        )
        .expect("a directory main");
        assert_eq!(entry.rule, EntryRule::Index);
        assert_eq!(
            entry.analysis,
            Path::new("/p/oh_modules/t1/dist/index.d.ets")
        );
    }

    #[test]
    fn an_escaping_entry_is_clamped_and_reported() {
        let dir = Path::new("/p/oh_modules/p");
        let manifest = PackageEntryManifest {
            main: Some("../outside.ets".into()),
            types: None,
        };
        // DevEco accepts a `types`/`main` that escapes; hapx clamps for safety
        // (documented divergence) and reports the declaration.
        assert_eq!(
            select_entry(Some(&manifest), dir, &files(&["/p/outside.ets"])),
            Err(EntryError::EscapesPackage {
                field: "main",
                value: "../outside.ets".into()
            })
        );
        let escaping_types = PackageEntryManifest {
            main: None,
            types: Some("../outside.d.ts".into()),
        };
        assert_eq!(
            select_entry(
                Some(&escaping_types),
                dir,
                &files(&["/p/outside.d.ts", "/p/oh_modules/p/index.ets"])
            ),
            Err(EntryError::EscapesPackage {
                field: "types",
                value: "../outside.d.ts".into()
            })
        );
    }
}
