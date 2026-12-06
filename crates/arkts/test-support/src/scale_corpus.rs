//! The versioned, deterministic large-project corpus for.
//!
//! # Why this exists
//!
//! The completion-scale corpus ([`crate::completion_scale`]) is defined by
//! **file count** (1k/4k/10k/50k). The interaction SLO is defined on **source
//! lines** — at least ten million real ones — and a file count cannot stand in
//! for that. This module is the one definition of that project, so the
//! generator, its manifest and the report consumers never disagree about what
//! "10M lines" means.
//!
//! # Versioning
//!
//! [`GENERATOR_VERSION`], [`DEFAULT_SEED`] and [`MODULES`] are part of the
//! corpus identity. A change to any of them moves [`ScaleManifest::tree_hash`]
//! and the manifest's `sdk_config_hash`, which is exactly what a report's frozen
//! identity header must pin. The generator therefore never changes silently:
//! the manifest records `generator_version` and `seed`, and the test
//! `same_seed_same_bytes_and_a_new_seed_moves_the_hash` fails if generation
//! stops being a pure function of the spec.
//!
//! # Determinism
//!
//! Generation is a pure function of [`CorpusSpec`]: no clock, no randomness, no
//! environment, no network, and no read outside the directory handed to
//! [`ScaleCorpus::write`]. Two runs on two machines produce byte-identical
//! trees. The seed only chooses the per-file block-count pattern and the
//! per-block body variant, both through integer arithmetic.
//!
//! # LOC algorithm
//!
//! [`LOC_ALGORITHM`] names the algorithm the manifest's line count is computed
//! with: the number of `\n`-terminated **physical lines** in every generated
//! `.ets` file. The generated text contains no comment-only or blank lines, so
//! physical lines, non-blank lines and code lines coincide; the manifest still
//! reports all three, so a future template that adds comments cannot silently
//! inflate the headline number. The target is a **floor**: the manifest reports
//! the lines actually written, which is at least the requested target.
//!
//! # What the corpus contains
//!
//! * [`MODULES`] real modules (`common` plus `feature_XX`), each with
//!   `build-profile.json5`, `module.json5`, `oh-package.json5` and a
//!   `src/main/ets` source root;
//! * every file imports a per-module `leaf.ets` (an intra-module edge) and,
//!   outside `common`, the shared `common/src/main/ets/file_0000.ets` (one
//!   cross-module edge);
//! * every block declares an interface, a class extending the imported base,
//!   four fields and five methods; the `add` method's body variant gives the
//!   method-body distribution;
//! * the per-file block count varies deterministically with the seed, so the
//!   file-size distribution is not a single bucket.
//!
//! # What it is not
//!
//! The corpus is synthetic. It is shaped like a DevEco project and it exercises
//! declaration, import/extends and body density, but its numbers are a workload
//! for measurement, never a claim about a real application.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use arkts_lsp::metrics::report::workload_hash;

/// The manifest schema name.
pub const MANIFEST_SCHEMA: &str = "arkts-lsp/scale-corpus-manifest";
/// The manifest schema version.
pub const MANIFEST_VERSION: u32 = 1;
/// The generator's name, part of every manifest.
pub const GENERATOR_NAME: &str = "hapx-scale-corpus";
/// The generator version. A bump invalidates every previous manifest.
pub const GENERATOR_VERSION: u32 = 1;
/// The default seed. Part of the corpus identity.
pub const DEFAULT_SEED: u64 = 0x0794_5eed;
/// The LOC algorithm the manifest's counts are computed with.
pub const LOC_ALGORITHM: &str = "physical_newline_terminated_lines";
/// Every corpus declares this many modules: `common` plus `feature_01`… .
pub const MODULES: usize = 20;
/// Lines in every file's import/export header.
pub const HEADER_LINES: usize = 6;
/// Lines in the per-module `leaf.ets` every file imports.
pub const LEAF_LINES: usize = 7;
/// Declarations one block contributes: interface, class, fields, methods.
pub const BLOCK_FIELDS: usize = 4;
/// Methods one block contributes (constructor, three accessors, `add`).
pub const BLOCK_METHODS: usize = 5;
/// The three body variants of `add`, in lines including its braces.
pub const ADD_BODY_VARIANTS: [usize; 3] = [3, 4, 5];
/// How many consecutive blocks cycle through [`ADD_BODY_VARIANTS`].
pub const BODY_VARIANT_CYCLE: usize = ADD_BODY_VARIANTS.len();

/// The sizes the contract names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScaleSize {
    /// One million source lines.
    M1,
    /// Five million source lines.
    M5,
    /// Ten million source lines.
    M10,
}

impl ScaleSize {
    /// Every size, in ascending order.
    pub const ALL: [ScaleSize; 3] = [ScaleSize::M1, ScaleSize::M5, ScaleSize::M10];

    /// The stable label used in file names and reports.
    pub const fn label(self) -> &'static str {
        match self {
            ScaleSize::M1 => "1m",
            ScaleSize::M5 => "5m",
            ScaleSize::M10 => "10m",
        }
    }

    /// The target source lines.
    pub const fn target_lines(self) -> u64 {
        match self {
            ScaleSize::M1 => 1_000_000,
            ScaleSize::M5 => 5_000_000,
            ScaleSize::M10 => 10_000_000,
        }
    }

    /// The `.ets` file count the corpus is laid out over.
    pub const fn files(self) -> usize {
        match self {
            ScaleSize::M1 => 1_000,
            ScaleSize::M5 => 5_000,
            ScaleSize::M10 => 10_000,
        }
    }

    /// Parse a size label (`1m`, `5m`, `10m`).
    pub fn from_label(label: &str) -> Option<ScaleSize> {
        ScaleSize::ALL
            .into_iter()
            .find(|size| size.label() == label.trim().to_ascii_lowercase())
    }
}

/// The shape of one corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorpusSpec {
    /// The requested size, when the spec came from [`CorpusSpec::of`].
    pub size: Option<ScaleSize>,
    /// The source-line floor the corpus must reach.
    pub target_lines: u64,
    /// The `.ets` file count (the `leaf.ets` files are additional).
    pub files: usize,
    /// The seed, part of the corpus identity.
    pub seed: u64,
}

impl CorpusSpec {
    /// The spec for one of the contract's sizes.
    pub const fn of(size: ScaleSize) -> CorpusSpec {
        CorpusSpec {
            size: Some(size),
            target_lines: size.target_lines(),
            files: size.files(),
            seed: DEFAULT_SEED,
        }
    }

    /// A spec with an arbitrary target, for a cheap CI test.
    pub const fn custom(target_lines: u64, files: usize, seed: u64) -> CorpusSpec {
        CorpusSpec {
            size: None,
            target_lines,
            files,
            seed,
        }
    }

    /// Every file gets at least one module, and the layout divides every file
    /// across [`MODULES`], so a spec is valid when it names at least one file
    /// per module and a positive target.
    pub const fn is_valid(&self) -> bool {
        self.target_lines > 0 && self.files >= MODULES && self.files.is_multiple_of(MODULES)
    }

    /// The spec's stable label: the named size or `custom-<lines>`.
    pub fn label(&self) -> String {
        match self.size {
            Some(size) => size.label().to_owned(),
            None => format!("custom-{}", self.target_lines),
        }
    }
}

/// One histogram row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    /// The bucket's inclusive-lower/exclusive-upper label.
    pub label: String,
    /// How many observations fell in it.
    pub count: u64,
}

/// The line counts the manifest reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocReport {
    /// [`LOC_ALGORITHM`].
    pub algorithm: String,
    /// `.ets` files written, including the per-module `leaf.ets`.
    pub source_files: u64,
    /// `\n`-terminated physical lines across those files.
    pub source_lines: u64,
    /// Lines with at least one non-whitespace byte.
    pub non_blank_lines: u64,
    /// Non-blank lines that are not comment-only. The generated text contains
    /// no comments, so this equals `non_blank_lines` today and the report keeps
    /// the distinction anyway.
    pub code_lines: u64,
    /// Total `.ets` bytes written.
    pub bytes: u64,
}

/// The declaration counts the manifest reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Declarations {
    /// Interfaces (one per block).
    pub interfaces: u64,
    /// Classes, including the per-module leaf classes (one per block plus one).
    pub classes: u64,
    /// Fields (four per block).
    pub fields: u64,
    /// Methods, constructors included (five per block).
    pub methods: u64,
    /// Type aliases (one per file).
    pub type_aliases: u64,
    /// Module-level constants (three per file).
    pub constants: u64,
}

/// The import/extends edges the manifest reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edges {
    /// Import statements across the corpus.
    pub import_edges: u64,
    /// Import statements whose target lives in another module.
    pub cross_module_import_edges: u64,
    /// `extends` clauses (one per block).
    pub extends_edges: u64,
}

/// One module's fanout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleFanout {
    /// The module name.
    pub module: String,
    /// Distinct modules its files import from.
    pub out_degree: usize,
    /// Distinct modules whose files import it.
    pub in_degree: usize,
    /// `.ets` files in the module, `leaf.ets` included.
    pub files: usize,
}

/// The module-shape report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModulesReport {
    /// [`MODULES`].
    pub count: usize,
    /// Files per module, `leaf.ets` included.
    pub files_per_module: usize,
    /// The largest out-degree.
    pub max_out_degree: usize,
    /// The largest in-degree.
    pub max_in_degree: usize,
    /// The mean out-degree in thousandths (integer, so the manifest stays
    /// byte-stable and never depends on float formatting).
    pub mean_out_degree_milli: u64,
    /// Every module's fanout, in module order.
    pub modules: Vec<ModuleFanout>,
}

/// The distributions the manifest reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Distribution {
    /// Files by generated line count.
    pub file_lines: Vec<Bucket>,
    /// Methods by body line count (braces included).
    pub method_body_lines: Vec<Bucket>,
}

/// One corpus manifest: the frozen identity of one generated tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaleManifest {
    /// [`MANIFEST_SCHEMA`].
    pub schema: String,
    /// [`MANIFEST_VERSION`].
    pub version: u32,
    /// [`GENERATOR_NAME`].
    pub generator: String,
    /// [`GENERATOR_VERSION`].
    pub generator_version: u32,
    /// The spec's label (`1m`, `5m`, `10m`, `custom-<lines>`).
    pub size: String,
    /// The requested source-line floor.
    pub target_lines: u64,
    /// The seed.
    pub seed: u64,
    /// The line counts actually written.
    pub loc: LocReport,
    /// The declaration counts.
    pub declarations: Declarations,
    /// The edge counts.
    pub edges: Edges,
    /// The module shape.
    pub modules: ModulesReport,
    /// The distributions.
    pub distribution: Distribution,
    /// The hash of the configuration surface: every generated manifest, the
    /// SDK identity the hermetic sessions serve, and the generator identity.
    pub sdk_config_hash: String,
    /// The FNV-1a hash over every written `.ets` path and its bytes.
    pub tree_hash: String,
}

impl ScaleManifest {
    /// One JSON document.
    pub fn json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// The per-file block-count pattern: `base` plus a seed-dependent offset in
/// `0..5`, so the file-size distribution is not one bucket.
const fn blocks_for(file_index: usize, base: usize, seed: u64) -> usize {
    let offset = ((file_index.wrapping_mul(7) as u64).wrapping_add(seed % 5) % 5) as usize;
    base + offset
}

/// The `add` method's body line count for one block variant.
const fn add_body_lines(block: usize) -> usize {
    ADD_BODY_VARIANTS[block % BODY_VARIANT_CYCLE]
}

/// Lines in the block at `block`, including its interface and class.
fn block_lines(block: usize) -> usize {
    // interface (5) + class header (1) + four fields (4) + constructor (3)
    // + three accessors (3 each) + add (variant) + closing brace (1).
    5 + 1 + 4 + 3 + 3 + 3 + 3 + add_body_lines(block) + 1
}

/// Lines in one rendered file with `blocks` blocks.
fn file_lines(blocks: usize) -> usize {
    HEADER_LINES + (0..blocks).map(block_lines).sum::<usize>()
}

/// The generated project, held as layout metadata only.
#[derive(Debug, Clone)]
pub struct ScaleCorpus {
    spec: CorpusSpec,
    /// The block count of each file, indexed by flat file index.
    block_counts: Vec<usize>,
}

impl ScaleCorpus {
    /// Build the corpus definition for `spec`.
    ///
    /// The per-file block count is chosen by the smallest base whose total line
    /// count reaches the target, so the generated tree is at or above the
    /// requested floor and the overshoot is bounded by one block per file.
    pub fn new(spec: CorpusSpec) -> Result<ScaleCorpus, String> {
        if !spec.is_valid() {
            return Err(format!(
                "the corpus spec needs a positive target and a file count that is at least \
                 {MODULES} and a multiple of it; got target_lines={} files={}",
                spec.target_lines, spec.files
            ));
        }
        let mut low = 1usize;
        let mut high = 1usize;
        while total_lines(high, &spec) < spec.target_lines {
            high = high.saturating_mul(2);
            if high > 1_000_000 {
                return Err("the requested target cannot be reached a file at a time".to_owned());
            }
        }
        while low < high {
            let middle = low + (high - low) / 2;
            if total_lines(middle, &spec) >= spec.target_lines {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        let block_counts: Vec<usize> = (0..spec.files)
            .map(|index| blocks_for(index, low, spec.seed))
            .collect();
        Ok(ScaleCorpus { spec, block_counts })
    }

    /// The spec this corpus was built from.
    pub const fn spec(&self) -> CorpusSpec {
        self.spec
    }

    /// The source lines the corpus will write: `>= spec.target_lines`.
    pub fn planned_lines(&self) -> u64 {
        let leaf = u64::try_from(MODULES * LEAF_LINES).unwrap_or(0);
        let files = self
            .block_counts
            .iter()
            .map(|blocks| u64::try_from(file_lines(*blocks)).unwrap_or(0))
            .sum::<u64>();
        files + leaf
    }

    /// The project-relative path of one source file.
    pub fn source_relative(&self, module: usize, sequence: usize) -> PathBuf {
        PathBuf::from(module_dir(module))
            .join("src/main/ets")
            .join(format!("file_{sequence:04}.ets"))
    }

    /// The project-relative path of one module's `leaf.ets`.
    pub fn leaf_relative(&self, module: usize) -> PathBuf {
        PathBuf::from(module_dir(module)).join("src/main/ets/leaf.ets")
    }

    /// The project-relative path of one module's `module.json5`.
    pub fn module_manifest_path(module: usize) -> PathBuf {
        PathBuf::from(module_dir(module)).join("module.json5")
    }

    /// Render one source file.
    fn render_file(&self, module: usize, sequence: usize, blocks: usize) -> String {
        let mut text = String::with_capacity(HEADER_LINES * 64 + blocks * 640);
        // The first import is the intra-module edge every file has.
        text.push_str("import { Leaf as Intra } from \"./leaf\";\n");
        if module == 0 {
            text.push_str("import { Leaf as Base } from \"./leaf\";\n");
        } else {
            // common/src/main/ets/file_0000.ets, relative to
            // modules/<module>/src/main/ets.
            let _ = writeln!(
                text,
                "import {{ Node0 as Base }} from \"../../../../common/src/main/ets/file_0000\";"
            );
        }
        let _ = writeln!(
            text,
            "export const marker_{sequence}: string = \"file-{sequence}\";"
        );
        let _ = writeln!(text, "export type Alias_{sequence} = Intra[];");
        let _ = writeln!(text, "const local_{sequence}: number = {sequence};");
        let _ = writeln!(
            text,
            "export const seed_{sequence}: number = local_{sequence} + 1;"
        );
        for block in 0..blocks {
            let adds = add_body_lines(block);
            let pushes = adds - 2;
            let _ = writeln!(text, "export interface Shape{block} {{");
            text.push_str("  readonly id: number;\n");
            text.push_str("  readonly label: string;\n");
            text.push_str("  readonly weight: number;\n");
            text.push_str("}\n");
            let _ = writeln!(text, "export class Node{block} extends Base {{");
            let _ = writeln!(text, "  private readonly id: number = {block};");
            let _ = writeln!(text, "  private readonly label: string = \"node-{block}\";");
            let _ = writeln!(text, "  private readonly weight: number = {block};");
            let _ = writeln!(text, "  private readonly children: Node{block}[] = [];");
            text.push_str("  constructor(id: number) {\n");
            text.push_str("    this.id = id;\n");
            text.push_str("  }\n");
            text.push_str("  idOf(): number {\n");
            text.push_str("    return this.id;\n");
            text.push_str("  }\n");
            text.push_str("  labelOf(): string {\n");
            text.push_str("    return this.label;\n");
            text.push_str("  }\n");
            text.push_str("  weightOf(): number {\n");
            text.push_str("    return this.weight;\n");
            text.push_str("  }\n");
            let _ = writeln!(text, "  add(child: Node{block}): void {{");
            for _ in 0..pushes {
                text.push_str("    this.children.push(child);\n");
            }
            text.push_str("  }\n");
            text.push_str("}\n");
        }
        text
    }

    /// Render one module's `leaf.ets`.
    fn render_leaf(&self, module: usize) -> String {
        format!(
            "export class Leaf {{\n  readonly tag: string;\n  constructor(tag: string) {{\n    \
             this.tag = tag;\n  }}\n}}\nexport const leafModule{module}: string = \"{module}\";\n",
        )
    }

    /// Write the whole project below `root` and return its manifest.
    ///
    /// Every file is rendered, written and dropped; the corpus never holds the
    /// tree's text. `root` is created if it does not exist. Nothing outside
    /// `root` is written.
    pub fn write(&self, root: &Path) -> io::Result<ScaleManifest> {
        // The tree hash is folded in as each file is written, so the generator
        // never retains the tree's text: a 10M corpus is ~222 MB of source and
        // holding it to hash at the end would defeat the streaming write.
        let mut tree_entries = String::new();
        let mut source_files = 0u64;
        let mut lines = 0u64;
        let mut non_blank = 0u64;
        let mut bytes = 0u64;
        let mut file_buckets = [0u64; FILE_BUCKETS.len()];
        let mut body_buckets = [0u64; BODY_BUCKETS.len()];
        let mut total_blocks = 0u64;
        let mut fanout = Vec::with_capacity(MODULES);

        for module in 0..MODULES {
            let leaf = self.render_leaf(module);
            let leaf_path = self.leaf_relative(module);
            write_file(root, &leaf_path, &leaf)?;
            lines += count_lines(&leaf);
            non_blank += count_non_blank(&leaf);
            bytes += u64::try_from(leaf.len()).unwrap_or(0);
            append_tree_entry(&mut tree_entries, &leaf_path, &leaf);
            source_files += 1;
            body_buckets[body_bucket(3)] += 1;

            let per_module = self.spec.files / MODULES;
            let mut module_files = 1usize;
            for sequence in 0..per_module {
                let flat = module * per_module + sequence;
                let blocks = self.block_counts[flat];
                let text = self.render_file(module, sequence, blocks);
                let path = self.source_relative(module, sequence);
                let file_lines = count_lines(&text);
                lines += file_lines;
                non_blank += count_non_blank(&text);
                bytes += u64::try_from(text.len()).unwrap_or(0);
                file_buckets[file_bucket(file_lines)] += 1;
                for block in 0..blocks {
                    body_buckets[body_bucket(add_body_lines(block))] += 1;
                    body_buckets[body_bucket(3)] += 4;
                }
                total_blocks += u64::try_from(blocks).unwrap_or(0);
                module_files += 1;
                write_file(root, &path, &text)?;
                append_tree_entry(&mut tree_entries, &path, &text);
                source_files += 1;
            }

            fanout.push(ModuleFanout {
                module: module_name(module),
                out_degree: usize::from(module != 0),
                in_degree: if module == 0 { MODULES - 1 } else { 0 },
                files: module_files,
            });
        }

        let config = config_texts();
        for (relative, text) in &config {
            write_file(root, relative, text)?;
        }

        let files = u64::try_from(self.spec.files).unwrap_or(0);
        let classes = total_blocks + u64::try_from(MODULES).unwrap_or(0);
        // Every `.ets` file carries two imports: the intra-module `leaf.ets`
        // edge and one secondary edge (`common`'s shared file for a feature
        // module, `leaf.ets` again for `common`).
        let import_edges = files.saturating_mul(2);
        let modules = ModulesReport {
            count: MODULES,
            files_per_module: usize::try_from(files).unwrap_or(0) / MODULES + 1,
            max_out_degree: 1,
            max_in_degree: MODULES - 1,
            mean_out_degree_milli: {
                let total = MODULES.saturating_sub(1);
                u64::try_from(total * 1000 / MODULES).unwrap_or(0)
            },
            modules: fanout,
        };
        let sdk_config_hash = workload_hash(&format!(
            "{GENERATOR_NAME}/{GENERATOR_VERSION}/{}/{}/{}",
            self.spec.seed,
            self.spec.target_lines,
            config
                .iter()
                .map(|(_, text)| text.as_str())
                .chain(std::iter::once(crate::hapx_session::SDK_IDENTITY))
                .collect::<String>()
        ));
        let tree_hash = workload_hash(&tree_entries);

        Ok(ScaleManifest {
            schema: MANIFEST_SCHEMA.to_owned(),
            version: MANIFEST_VERSION,
            generator: GENERATOR_NAME.to_owned(),
            generator_version: GENERATOR_VERSION,
            size: self.spec.label(),
            target_lines: self.spec.target_lines,
            seed: self.spec.seed,
            loc: LocReport {
                algorithm: LOC_ALGORITHM.to_owned(),
                source_files,
                source_lines: lines,
                non_blank_lines: non_blank,
                code_lines: non_blank,
                bytes,
            },
            declarations: Declarations {
                interfaces: total_blocks,
                classes,
                fields: total_blocks * u64::try_from(BLOCK_FIELDS).unwrap_or(0),
                methods: total_blocks * u64::try_from(BLOCK_METHODS).unwrap_or(0)
                    + u64::try_from(MODULES).unwrap_or(0),
                type_aliases: files,
                constants: files * 3,
            },
            edges: Edges {
                import_edges,
                cross_module_import_edges: files - files / u64::try_from(MODULES).unwrap_or(1),
                extends_edges: total_blocks,
            },
            modules,
            distribution: Distribution {
                file_lines: FILE_BUCKETS
                    .iter()
                    .zip(file_buckets)
                    .map(|(label, count)| Bucket {
                        label: (*label).to_owned(),
                        count,
                    })
                    .collect(),
                method_body_lines: BODY_BUCKETS
                    .iter()
                    .zip(body_buckets)
                    .map(|(label, count)| Bucket {
                        label: (*label).to_owned(),
                        count,
                    })
                    .collect(),
            },
            sdk_config_hash,
            tree_hash,
        })
    }

    /// Generate the corpus below `root`, or reuse a tree previously generated
    /// for the same spec.
    ///
    /// Reuse is trusted only when `manifest.json` names this size, generator
    /// version and seed **and** the tree still hashes to the manifest's
    /// `tree_hash`: a stale, interrupted or hand-edited tree is regenerated
    /// rather than measured under the wrong identity. The `bool` reports
    /// whether the tree was reused (`true`) or generated (`false`).
    pub fn ensure(size: ScaleSize, root: &Path) -> io::Result<(ScaleManifest, bool)> {
        let manifest_path = root.join("manifest.json");
        let corpus = ScaleCorpus::new(CorpusSpec::of(size))
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidInput, reason))?;
        if let Ok(text) = std::fs::read_to_string(&manifest_path)
            && let Ok(manifest) = serde_json::from_str::<ScaleManifest>(&text)
            && manifest.size == size.label()
            && manifest.generator_version == GENERATOR_VERSION
            && manifest.seed == DEFAULT_SEED
            && verify_tree(&corpus, root, &manifest.tree_hash).unwrap_or(false)
        {
            return Ok((manifest, true));
        }
        let manifest = corpus.write(root)?;
        let json = manifest.json().map_err(io::Error::other)?;
        std::fs::write(&manifest_path, json)?;
        Ok((manifest, false))
    }
}

/// The file-size histogram's bucket labels.
pub const FILE_BUCKETS: [&str; 5] = ["<256", "256-511", "512-1023", "1024-2047", ">=2048"];
/// The method-body histogram's bucket labels.
pub const BODY_BUCKETS: [&str; 3] = ["3", "4", "5"];

/// The total lines a base block count would write for `spec`.
fn total_lines(base: usize, spec: &CorpusSpec) -> u64 {
    let files = (0..spec.files)
        .map(|index| u64::try_from(file_lines(blocks_for(index, base, spec.seed))).unwrap_or(0))
        .sum::<u64>();
    files + u64::try_from(MODULES * LEAF_LINES).unwrap_or(0)
}

/// The module directory name.
pub fn module_dir(module: usize) -> String {
    if module == 0 {
        "modules/common".to_owned()
    } else {
        format!("modules/feature_{module:02}")
    }
}

/// The module's declared name.
pub fn module_name(module: usize) -> String {
    if module == 0 {
        "common".to_owned()
    } else {
        format!("feature_{module:02}")
    }
}

/// The configuration surface every corpus writes, in a fixed order.
fn config_texts() -> Vec<(PathBuf, String)> {
    let mut texts = Vec::new();
    texts.push((
        PathBuf::from("build-profile.json5"),
        format!(
            "{{\n  \"app\": {{\n    \"products\": [\n      {{\n        \"name\": \"default\",\n        \
             \"compileSdkVersion\": \"5.0.0(12)\",\n        \"compatibleSdkVersion\": \
             \"5.0.0(12)\"\n      }}\n    ]\n  }},\n  \"modules\": [\n{}\n  ]\n}}\n",
            (0..MODULES)
                .map(|module| format!(
                    "    {{ \"name\": \"{}\", \"srcPath\": \"./{}\" }}",
                    module_name(module),
                    module_dir(module)
                ))
                .collect::<Vec<_>>()
                .join(",\n")
        ),
    ));
    texts.push((
        PathBuf::from("AppScope/app.json5"),
        "{ \"app\": { \"bundleName\": \"com.example.scale\", \"versionCode\": 1000000, \
         \"versionName\": \"1.0.0\" } }\n"
            .to_owned(),
    ));
    texts.push((
        PathBuf::from("oh-package.json5"),
        "{ \"name\": \"scale-project\", \"version\": \"1.0.0\" }\n".to_owned(),
    ));
    for module in 0..MODULES {
        texts.push((
            ScaleCorpus::module_manifest_path(module),
            format!(
                "{{\n  \"module\": {{\n    \"name\": \"{}\",\n    \"type\": \"har\",\n    \
                 \"srcEntry\": \"./src/main/ets/file_0000.ets\"\n  }}\n}}\n",
                module_name(module)
            ),
        ));
        texts.push((
            PathBuf::from(module_dir(module)).join("oh-package.json5"),
            format!(
                "{{\n  \"name\": \"@scale/{}\",\n  \"version\": \"1.0.0\"{}}}\n",
                module_name(module),
                if module == 0 {
                    String::new()
                } else {
                    ",\n  \"dependencies\": { \"@scale/common\": \"file:../common\" }".to_owned()
                }
            ),
        ));
    }
    texts
}

/// The histogram bucket of one file's line count.
fn file_bucket(lines: u64) -> usize {
    match lines {
        0..=255 => 0,
        256..=511 => 1,
        512..=1023 => 2,
        1024..=2047 => 3,
        _ => 4,
    }
}

/// The histogram bucket of one method body's line count.
fn body_bucket(lines: usize) -> usize {
    match lines {
        0..=3 => 0,
        4 => 1,
        _ => 2,
    }
}

/// `\n`-terminated physical lines.
fn count_lines(text: &str) -> u64 {
    u64::try_from(text.matches('\n').count()).unwrap_or(u64::MAX)
}

/// Lines with at least one non-whitespace byte.
fn count_non_blank(text: &str) -> u64 {
    u64::try_from(text.lines().filter(|line| !line.trim().is_empty()).count()).unwrap_or(u64::MAX)
}

/// Append one `.ets` file to the running tree hash, in write order.
fn append_tree_entry(into: &mut String, relative: &Path, text: &str) {
    let _ = writeln!(into, "{}\t{}", relative.display(), workload_hash(text));
}

/// Verify that the tree below `root` still hashes to `expected`.
///
/// Reuse of a previously generated corpus must not trust `manifest.json`: an
/// interrupted write, a stale tree from another generator, or an edited file
/// would silently change the workload a report describes. The check re-reads
/// every `.ets` file in the generator's order and compares the FNV-1a hash, so
/// it costs one pass over the tree (about a second at 10M) and is exact.
pub fn verify_tree(corpus: &ScaleCorpus, root: &Path, expected: &str) -> io::Result<bool> {
    let mut entries = String::new();
    for module in 0..MODULES {
        let leaf = corpus.leaf_relative(module);
        let text = std::fs::read_to_string(root.join(&leaf))?;
        append_tree_entry(&mut entries, &leaf, &text);
        let per_module = corpus.spec.files / MODULES;
        for sequence in 0..per_module {
            let path = corpus.source_relative(module, sequence);
            let text = std::fs::read_to_string(root.join(&path))?;
            append_tree_entry(&mut entries, &path, &text);
        }
    }
    Ok(workload_hash(&entries) == expected)
}

/// Write one file, creating its parent directories.
fn write_file(root: &Path, relative: &Path, text: &str) -> io::Result<()> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(&path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cheap spec: 60 files over the 20 modules, about 120k lines, so the
    /// per-file sizes straddle two histogram buckets without costing a run.
    fn cheap_spec() -> CorpusSpec {
        CorpusSpec::custom(120_000, 60, DEFAULT_SEED)
    }

    /// Re-count every generated `.ets` under `root`, so the manifest cannot
    /// drift from the files it describes.
    fn lines_on_disk(root: &Path) -> u64 {
        let mut total = 0;
        let mut stack = vec![root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|extension| extension == "ets") {
                    let text = std::fs::read_to_string(&path).expect("read");
                    total += count_lines(&text);
                }
            }
        }
        total
    }

    #[test]
    fn the_contract_sizes_plan_at_least_their_target_lines() {
        for size in ScaleSize::ALL {
            let corpus = ScaleCorpus::new(CorpusSpec::of(size)).expect("the size is valid");
            assert!(
                corpus.planned_lines() >= size.target_lines(),
                "{} plans {} lines, below its {} target",
                size.label(),
                corpus.planned_lines(),
                size.target_lines()
            );
        }
    }

    #[test]
    fn a_ten_million_line_plan_costs_about_ten_thousand_files() {
        let corpus = ScaleCorpus::new(CorpusSpec::of(ScaleSize::M10)).expect("valid");
        assert_eq!(corpus.spec().files, 10_000);
        let planned = corpus.planned_lines();
        assert!(
            (10_000_000..10_100_000).contains(&planned),
            "10m plans {planned} lines"
        );
    }

    #[test]
    fn the_loc_algorithm_is_recorded_and_the_counts_agree_with_the_text() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        let corpus = ScaleCorpus::new(cheap_spec()).expect("valid");
        let manifest = corpus.write(directory.path()).expect("write");
        assert_eq!(manifest.loc.algorithm, LOC_ALGORITHM);
        assert_eq!(manifest.schema, MANIFEST_SCHEMA);
        assert_eq!(manifest.version, MANIFEST_VERSION);
        assert_eq!(manifest.generator_version, GENERATOR_VERSION);
        assert!(manifest.loc.source_lines >= 120_000);
        assert_eq!(manifest.loc.source_lines, manifest.loc.non_blank_lines);
        assert_eq!(manifest.loc.code_lines, manifest.loc.non_blank_lines);
        assert_eq!(
            manifest.loc.source_lines,
            lines_on_disk(directory.path()),
            "the manifest's line count is the text that was written"
        );
        assert_eq!(
            manifest.loc.source_files,
            u64::try_from(corpus.spec().files + MODULES).unwrap_or(0)
        );
    }

    #[test]
    fn same_seed_same_bytes_and_a_new_seed_moves_the_hash() {
        let first = tempfile::TempDir::new().expect("tempdir");
        let second = tempfile::TempDir::new().expect("tempdir");
        let corpus = ScaleCorpus::new(cheap_spec()).expect("valid");
        let a = corpus.write(first.path()).expect("first write");
        let b = corpus.write(second.path()).expect("second write");
        assert_eq!(a.tree_hash, b.tree_hash);
        assert_eq!(a.loc, b.loc);
        assert_eq!(a.sdk_config_hash, b.sdk_config_hash);

        let other =
            ScaleCorpus::new(CorpusSpec::custom(120_000, 60, DEFAULT_SEED + 1)).expect("valid");
        let third = tempfile::TempDir::new().expect("tempdir");
        let c = other.write(third.path()).expect("third write");
        assert_ne!(a.tree_hash, c.tree_hash);
        assert_ne!(a.sdk_config_hash, c.sdk_config_hash);
    }

    #[test]
    fn the_manifest_declares_edges_fanout_and_distributions() {
        let directory = tempfile::TempDir::new().expect("tempdir");
        let corpus = ScaleCorpus::new(cheap_spec()).expect("valid");
        let manifest = corpus.write(directory.path()).expect("write");
        assert_eq!(manifest.modules.count, MODULES);
        assert_eq!(manifest.modules.max_out_degree, 1);
        assert_eq!(manifest.modules.max_in_degree, MODULES - 1);
        assert_eq!(manifest.modules.modules.len(), MODULES);
        assert!(
            manifest.edges.cross_module_import_edges > 0,
            "feature modules import common"
        );
        let files = u64::try_from(corpus.spec().files).unwrap_or(0);
        assert_eq!(manifest.edges.import_edges, files * 2);
        assert_eq!(
            manifest.edges.cross_module_import_edges,
            files - files / MODULES as u64
        );
        assert_eq!(
            manifest.edges.extends_edges,
            manifest.declarations.classes - MODULES as u64
        );
        assert_eq!(
            manifest.declarations.classes,
            manifest.declarations.interfaces + MODULES as u64
        );
        let bucketed: u64 = manifest
            .distribution
            .file_lines
            .iter()
            .map(|bucket| bucket.count)
            .sum();
        assert_eq!(
            bucketed, files,
            "every file lands in exactly one size bucket"
        );
        assert!(
            manifest
                .distribution
                .file_lines
                .iter()
                .filter(|bucket| bucket.count > 0)
                .count()
                >= 2,
            "the seeded block pattern gives the tree more than one file size"
        );
        assert!(
            manifest
                .distribution
                .method_body_lines
                .iter()
                .filter(|bucket| bucket.count > 0)
                .count()
                >= 2,
            "the add body variant gives more than one method-body size"
        );
        assert!(
            manifest
                .distribution
                .method_body_lines
                .iter()
                .map(|bucket| bucket.count)
                .sum::<u64>()
                > 0
        );
    }

    #[test]
    fn an_invalid_spec_is_refused_by_name() {
        assert!(!CorpusSpec::custom(1_000, MODULES - 1, DEFAULT_SEED).is_valid());
        assert!(ScaleCorpus::new(CorpusSpec::custom(0, MODULES, DEFAULT_SEED)).is_err());
    }
}
