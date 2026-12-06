//! The persistent public-surface index's on-disk rows and codec.
//!
//! # What a generation holds
//!
//! A generation is one **manifest** plus a bounded set of **shard** files:
//!
//! * the manifest carries the [`IndexIdentity`](super::identity::IndexIdentity)
//!   it was written for, one [`FileRow`] per source file (the file's content
//!   digest, its parse-configuration digest and the digest of its **own public
//!   surface**), the coverage and statistics rows, and the shard index (which
//!   bucket file holds which modules, with its checksum);
//! * a shard file carries the [`ModuleRow`]s of one bucket: a module's target,
//!   URI, identity, tier, entry specifier, completeness, its published exports,
//!   its **occurrence postings** and the `(path, surface digest)` pairs it
//!   consumed while being assembled.
//!
//! # The occurrence posting (schema 2)
//!
//! A [`PostingRow`] is one **clause-level occurrence** of a declaration
//! identity: the module spells the declaration at `(start, end)` and the
//! identity itself is the row's `(declaration_path, declaration_start,
//! declaration_end)` — the same [`DeclarationSite`] the export rows carry, not
//! a second name-keyed symbol table. Two kinds of rows exist:
//!
//! * an **import binding** row (`binding = true`) records that this module's
//!   import clause resolves to the identity, and where the imported-name token
//!   is; the query still loads the module for the binding's use sites and local
//!   alias, which are body text rather than clause text;
//! * a **publication** row (`binding = false`) records one token of a keyed
//!   re-export (`export { X } from './m'`) that names the identity, so a barrel
//!   a rename never otherwise reads can answer its clause occurrences from the
//!   generation.
//!
//! Bare use sites are deliberately **not** persisted: they are body text, and
//! recording them would make a body edit rewrite a module row, which is exactly
//! the invalidation the public-surface digest exists to avoid. The posting
//! therefore names the modules a query must resolve live and carries the clause
//! positions it can answer without loading them; it is an accelerator over the
//! same resolution, never a second one.
//!
//! The `consumed` pairs are what makes invalidation **precise**: a module is
//! reusable exactly when every surface it was assembled from still has the
//! digest it had, so a body-only edit (same surface, new content) invalidates
//! nothing while a surface edit invalidates exactly the modules that read it.
//! Besides the module's own file and its `export *` chain, the record names
//! every resolved import target that is itself an indexed module: a module's
//! member and heritage rows resolve inherited members and annotated value types
//! through its imports, so a targeted rebuild that ignored those edges would
//! keep stale rows when a base class in another file moved.
//!
//! # The format
//!
//! Everything is little-endian fixed-width integers, length-prefixed UTF-8
//! strings and byte strings, in table order: no Rust pointers, no padding, no
//! alignment requirement. The file is therefore readable straight out of a
//! read-only mapping ([`crate::index::persistent`] maps it through
//! `arkts-mmap-text`), and a reader that does not know a field's meaning can
//! still skip it by its length. Every file ends with the SHA-256 of everything
//! before it, so a truncated or edited file is refused rather than decoded into
//! plausible nonsense.
//!
//! Decoding never panics: every read is bounds-checked and every string is
//! UTF-8-validated, and a failure is a [`CodecError`] the loader turns into an
//! exact rebuild.

use std::path::PathBuf;

use crate::analysis::imports::catalog::{
    CatalogExport, DeclarationSite, HeritageRow, ImportForm, MemberRow, ModuleIdentity, ModuleTier,
};
use crate::analysis::item_tree::SymbolSpaces;
use crate::syntax::ast::ItemKind;
use crate::syntax::typed_ast::declarations::HeritageRelation;
use crate::text::TextRange;

use super::identity::INDEX_SCHEMA_VERSION;

/// The file magic every index file starts with.
pub const INDEX_MAGIC: [u8; 8] = *b"HAPXPSI\x01";

/// How many shard files a generation is partitioned into.
///
/// A module's bucket is a stable hash of its target path, so the partition is
/// deterministic across processes and a rebuild rewrites only the buckets whose
/// modules actually changed. The number bounds the file count (64 files however
/// large the project is) while keeping a bucket small enough that rewriting one
/// is cheap.
pub const SHARD_BUCKETS: usize = 64;

/// The bucket a target path belongs to.
pub fn bucket_of(target: &std::path::Path) -> usize {
    use sha2::{Digest, Sha256};
    let target = crate::base_db::path_key(target);
    let digest = Sha256::digest(target.display().to_string().as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    (u64::from_le_bytes(first) as usize) % SHARD_BUCKETS
}

/// One source file's row: what the generation knew about the file itself.
///
/// It is deliberately *not* the file's surface: the surface is only needed to
/// assemble modules, and every module records the surface digests it consumed.
/// The row is what decides whether a file must be re-lowered at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub path: PathBuf,
    /// The digest of the file's published text.
    pub content: String,
    /// The digest of the file's parse configuration.
    pub config: String,
    /// The digest of the file's **own** public surface: its keyed exports and
    /// its `export *` edges, independent of any body text.
    pub surface: String,
}

/// One clause-level occurrence of a declaration identity, in the module that
/// spells it.
///
/// The **key** is `(declaration_path, declaration_start, declaration_end)` — the
/// [`DeclarationSite`] the export rows already carry. `declaration_name` is the
/// name the declaring token spells; it must agree across every row of one
/// identity, and a generation where it does not is treated as uncovered (the
/// consumers fall back to the live enumeration) rather than trusted.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PostingRow {
    pub declaration_path: PathBuf,
    pub declaration_start: u32,
    pub declaration_end: u32,
    pub declaration_name: String,
    /// The occurrence in this module: the imported-name token of an import
    /// clause, or one of a keyed re-export's two names.
    pub start: u32,
    pub end: u32,
    /// The name the occurrence spells (the exported name the row publishes).
    pub text: String,
    /// Whether this module also holds an import binding that resolves to the
    /// declaration. A `true` row tells the consumer to resolve this module's
    /// use sites live; it also marks the occurrence above as the binding's
    /// imported-name token.
    pub binding: bool,
}

impl PostingRow {
    /// The declaration identity this row is keyed by.
    pub fn declaration(&self) -> DeclarationSite {
        DeclarationSite {
            path: self.declaration_path.clone(),
            name_range: TextRange::new(self.declaration_start.into(), self.declaration_end.into()),
        }
    }
}

/// One module's row: the assembled public surface the catalog publishes for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRow {
    pub target: PathBuf,
    pub uri: String,
    pub identity: ModuleIdentity,
    pub tier: ModuleTier,
    pub entry_specifier: Option<String>,
    pub complete: bool,
    pub exports: Vec<CatalogExport>,
    /// The **public members** of the declarations this module declares, each
    /// tied to its owner's declaration identity, sorted.
    pub members: Vec<MemberRow>,
    /// The **heritage relations** those declarations spell, sorted.
    pub heritage: Vec<HeritageRow>,
    /// The module's own clause-level occurrences of declaration identities,
    /// sorted and deduplicated: one row per import binding that resolves to a
    /// declaration of an indexed module, plus one row per token of a keyed
    /// re-export that names one. See [`PostingRow`].
    pub postings: Vec<PostingRow>,
    /// The `(path, surface digest)` pairs this surface was assembled from,
    /// sorted and deduplicated: its own file, its `export *` targets,
    /// import-forwarded declarations and every resolved import that is itself
    /// an indexed module (the member/heritage dependencies).
    pub consumed: Vec<(PathBuf, String)>,
}

/// The coverage summary a generation carries, in the catalog's own vocabulary.
///
/// The gaps are persisted as their `Debug` spelling plus a stable tag: they are
/// a diagnostic projection, and the tag is what a reader matches on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CoverageRow {
    pub project_files: usize,
    pub project_loaded: usize,
    pub sdk_packages: usize,
    pub sdk_loaded: usize,
    pub packages: usize,
    pub truncated_modules: usize,
    pub module_list_complete: bool,
    pub complete: bool,
    pub gaps: Vec<String>,
}

/// What one generation holds, for a report. Measurement state: no answer reads
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexStats {
    pub files: usize,
    pub modules: usize,
    pub declarations: usize,
    pub edges: usize,
    pub shards: usize,
    pub shard_bytes: u64,
    /// Public member rows the generation holds.
    pub members: usize,
    /// Heritage relations it holds.
    pub heritage_edges: usize,
    /// Clause-level occurrence posting rows the generation holds.
    pub posting_rows: usize,
    /// `export *` cycles the assembly stopped on, so a warm generation reports
    /// the same figure the live build does.
    pub reexport_cycles: usize,
    /// Export rows whose declaration could not be resolved while their member
    /// rows were assembled — a forwarded module that is missing or unparsable,
    /// for instance. Such a name publishes no member rows, and this count is
    /// what keeps that from being indistinguishable from a genuinely empty
    /// surface.
    ///
    /// It is a **persisted stats counter, not a `CoverageGap`**: the coverage
    /// row's gaps are the catalog's own completeness vocabulary, while this is
    /// the member-row assembly's own record. A consumer that wants the gap in
    /// the coverage report would have to fold it in there, which would change
    /// that vocabulary — deliberately not done here.
    pub unresolved_member_owners: usize,
}

/// One shard file's entry in the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardEntry {
    pub bucket: usize,
    pub modules: usize,
    pub bytes: u64,
    /// The SHA-256 of the shard file's bytes, so an unchanged bucket is
    /// recognisable without decoding it.
    pub checksum: String,
}

/// Everything the manifest carries, before encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub identity: super::identity::IndexIdentity,
    pub files: Vec<FileRow>,
    pub shards: Vec<ShardEntry>,
    pub coverage: CoverageRow,
    pub stats: IndexStats,
}

/// Why a byte string is not a decodable index file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// The file does not start with [`INDEX_MAGIC`].
    Magic,
    /// The file's schema version is not [`INDEX_SCHEMA_VERSION`].
    Schema { found: u32 },
    /// The trailing checksum does not match the bytes before it.
    Checksum,
    /// The bytes end in the middle of a field.
    Truncated,
    /// A length prefix points outside the file, or a count is absurd.
    Bounds { what: &'static str },
    /// A string field is not valid UTF-8.
    Utf8 { what: &'static str },
    /// A tagged field holds a value this schema does not define.
    Tag { what: &'static str, tag: u8 },
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CodecError::Magic => formatter.write_str("not an index file (bad magic)"),
            CodecError::Schema { found } => {
                write!(
                    formatter,
                    "index schema {found} is not {INDEX_SCHEMA_VERSION}"
                )
            }
            CodecError::Checksum => formatter.write_str("index checksum mismatch"),
            CodecError::Truncated => formatter.write_str("index file is truncated"),
            CodecError::Bounds { what } => {
                write!(formatter, "index field `{what}` is out of bounds")
            }
            CodecError::Utf8 { what } => write!(formatter, "index field `{what}` is not UTF-8"),
            CodecError::Tag { what, tag } => {
                write!(formatter, "index field `{what}` has unknown tag {tag}")
            }
        }
    }
}

// ---------------------------------------------------------------- encoding

fn put_u8(out: &mut Vec<u8>, value: u8) {
    out.push(value);
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bool(out: &mut Vec<u8>, value: bool) {
    put_u8(out, u8::from(value));
}

fn put_str(out: &mut Vec<u8>, value: &str) {
    put_u32(out, value.len() as u32);
    out.extend_from_slice(value.as_bytes());
}

fn put_count(out: &mut Vec<u8>, value: usize) {
    put_u32(out, u32::try_from(value).unwrap_or(u32::MAX));
}

fn put_range(out: &mut Vec<u8>, range: TextRange) {
    put_u32(out, u32::from(range.start()));
    put_u32(out, u32::from(range.end()));
}

fn put_path(out: &mut Vec<u8>, path: &std::path::Path) {
    // The format stores paths as UTF-8. `SurfaceIndex::publish` refuses a
    // generation that holds a path which is not valid UTF-8 *before* it encodes
    // anything, so this writer is never handed one; the lossy spelling is a
    // last-resort rendering, not a supported encoding.
    put_str(out, &path.display().to_string());
}

fn put_identity(out: &mut Vec<u8>, identity: &ModuleIdentity) {
    match identity {
        ModuleIdentity::Sdk(name) => {
            put_u8(out, 1);
            put_str(out, name);
        }
        ModuleIdentity::Package(name) => {
            put_u8(out, 2);
            put_str(out, name);
        }
        ModuleIdentity::File(path) => {
            put_u8(out, 3);
            put_path(out, path);
        }
    }
}

fn put_tier(out: &mut Vec<u8>, tier: ModuleTier) {
    put_u8(
        out,
        match tier {
            ModuleTier::Project => 1,
            ModuleTier::Package => 2,
            ModuleTier::SdkKit => 3,
            ModuleTier::SdkOhos => 4,
        },
    );
}

fn put_export(out: &mut Vec<u8>, export: &CatalogExport) {
    put_str(out, &export.exported_name);
    put_str(out, &export.local_name);
    put_u8(out, export.kind.tag());
    put_u8(out, export.spaces.bits());
    put_u8(out, export.form.tag());
    match &export.signature {
        Some(signature) => {
            put_bool(out, true);
            put_str(out, signature);
        }
        None => put_bool(out, false),
    }
    put_path(out, &export.declaration.path);
    put_range(out, export.declaration.name_range);
}

/// Encode the manifest's payload (everything between the header and the
/// checksum).
pub fn encode_manifest(manifest: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    // The semantics version is part of the payload as well as the directory
    // name: the name is a digest, so a hand-built or colliding directory must
    // still be caught by the file's own contents.
    put_u32(&mut out, manifest.identity.semantics);
    put_str(&mut out, &manifest.identity.build);
    put_str(&mut out, &manifest.identity.sdk);
    put_str(&mut out, &manifest.identity.config);
    put_str(&mut out, &manifest.identity.project);

    put_count(&mut out, manifest.files.len());
    for file in &manifest.files {
        put_path(&mut out, &file.path);
        put_str(&mut out, &file.content);
        put_str(&mut out, &file.config);
        put_str(&mut out, &file.surface);
    }

    put_count(&mut out, manifest.shards.len());
    for shard in &manifest.shards {
        put_u32(&mut out, shard.bucket as u32);
        put_count(&mut out, shard.modules);
        put_u64(&mut out, shard.bytes);
        put_str(&mut out, &shard.checksum);
    }

    put_count(&mut out, manifest.coverage.project_files);
    put_count(&mut out, manifest.coverage.project_loaded);
    put_count(&mut out, manifest.coverage.sdk_packages);
    put_count(&mut out, manifest.coverage.sdk_loaded);
    put_count(&mut out, manifest.coverage.packages);
    put_count(&mut out, manifest.coverage.truncated_modules);
    put_bool(&mut out, manifest.coverage.module_list_complete);
    put_bool(&mut out, manifest.coverage.complete);
    put_count(&mut out, manifest.coverage.gaps.len());
    for gap in &manifest.coverage.gaps {
        put_str(&mut out, gap);
    }

    put_count(&mut out, manifest.stats.files);
    put_count(&mut out, manifest.stats.modules);
    put_count(&mut out, manifest.stats.declarations);
    put_count(&mut out, manifest.stats.edges);
    put_count(&mut out, manifest.stats.shards);
    put_u64(&mut out, manifest.stats.shard_bytes);
    put_count(&mut out, manifest.stats.reexport_cycles);
    put_count(&mut out, manifest.stats.members);
    put_count(&mut out, manifest.stats.heritage_edges);
    put_count(&mut out, manifest.stats.unresolved_member_owners);
    put_count(&mut out, manifest.stats.posting_rows);
    out
}

// Measurement state for the "the no-dirty observation re-encodes no shard"
// pin (`persistent.rs`'s unit test); compiled only into test builds. It is
// thread-local because the test harness runs unit tests in parallel and other
// tests in this module encode shards too.
#[cfg(test)]
thread_local! {
    static ENCODE_SHARD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many shard payloads the current thread has encoded.
#[cfg(test)]
pub(crate) fn encode_shard_calls() -> usize {
    ENCODE_SHARD_CALLS.with(std::cell::Cell::get)
}

/// Encode one shard's payload.
pub fn encode_shard(modules: &[ModuleRow]) -> Vec<u8> {
    #[cfg(test)]
    ENCODE_SHARD_CALLS.with(|calls| calls.set(calls.get() + 1));
    let mut out = Vec::new();
    put_count(&mut out, modules.len());
    for module in modules {
        put_path(&mut out, &module.target);
        put_str(&mut out, &module.uri);
        put_identity(&mut out, &module.identity);
        put_tier(&mut out, module.tier);
        match &module.entry_specifier {
            Some(specifier) => {
                put_bool(&mut out, true);
                put_str(&mut out, specifier);
            }
            None => put_bool(&mut out, false),
        }
        put_bool(&mut out, module.complete);
        put_count(&mut out, module.exports.len());
        for export in &module.exports {
            put_export(&mut out, export);
        }
        put_count(&mut out, module.members.len());
        for member in &module.members {
            put_path(&mut out, &member.owner_path);
            put_u32(&mut out, member.owner_start);
            put_u32(&mut out, member.owner_end);
            put_str(&mut out, &member.name);
            put_u8(&mut out, member.kind.tag());
        }
        put_count(&mut out, module.heritage.len());
        for row in &module.heritage {
            put_path(&mut out, &row.owner_path);
            put_u32(&mut out, row.owner_start);
            put_u32(&mut out, row.owner_end);
            put_u8(&mut out, row.relation.tag());
            put_str(&mut out, &row.name);
            put_str(&mut out, &row.target);
        }
        put_count(&mut out, module.consumed.len());
        for (path, digest) in &module.consumed {
            put_path(&mut out, path);
            put_str(&mut out, digest);
        }
        put_count(&mut out, module.postings.len());
        for posting in &module.postings {
            put_path(&mut out, &posting.declaration_path);
            put_u32(&mut out, posting.declaration_start);
            put_u32(&mut out, posting.declaration_end);
            put_str(&mut out, &posting.declaration_name);
            put_u32(&mut out, posting.start);
            put_u32(&mut out, posting.end);
            put_str(&mut out, &posting.text);
            put_bool(&mut out, posting.binding);
        }
    }
    out
}

/// A file's full bytes: header, payload, checksum.
pub fn frame(payload: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut out = Vec::with_capacity(payload.len() + 64);
    out.extend_from_slice(&INDEX_MAGIC);
    put_u32(&mut out, INDEX_SCHEMA_VERSION);
    out.extend_from_slice(payload);
    let checksum = Sha256::digest(&out);
    out.extend_from_slice(&checksum);
    out
}

// ---------------------------------------------------------------- decoding

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes, at: 0 }
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], CodecError> {
        let end = self
            .at
            .checked_add(len)
            .ok_or(CodecError::Bounds { what })?;
        if end > self.bytes.len() {
            return Err(CodecError::Bounds { what });
        }
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, CodecError> {
        Ok(self.take(1, what)?[0])
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, CodecError> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self, what: &'static str) -> Result<u64, CodecError> {
        let bytes = self.take(8, what)?;
        let mut raw = [0u8; 8];
        raw.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(raw))
    }

    fn bool(&mut self, what: &'static str) -> Result<bool, CodecError> {
        Ok(self.u8(what)? != 0)
    }

    /// A count that must not exceed the remaining bytes: a length prefix is
    /// attacker-controlled in a corrupt file, so it is bounded by the file size
    /// before it is used to size anything.
    fn count(&mut self, what: &'static str) -> Result<usize, CodecError> {
        let value = self.u32(what)? as usize;
        if value > self.bytes.len() {
            return Err(CodecError::Bounds { what });
        }
        Ok(value)
    }

    fn str(&mut self, what: &'static str) -> Result<String, CodecError> {
        let len = self.u32(what)? as usize;
        let bytes = self.take(len, what)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| CodecError::Utf8 { what })
    }

    fn path(&mut self, what: &'static str) -> Result<PathBuf, CodecError> {
        Ok(PathBuf::from(self.str(what)?))
    }

    fn range(&mut self, what: &'static str) -> Result<TextRange, CodecError> {
        let start = self.u32(what)?;
        let end = self.u32(what)?;
        if end < start {
            return Err(CodecError::Bounds { what });
        }
        Ok(TextRange::new(start.into(), end.into()))
    }

    fn identity(&mut self) -> Result<ModuleIdentity, CodecError> {
        let tag = self.u8("module identity")?;
        match tag {
            1 => Ok(ModuleIdentity::Sdk(self.str("sdk name")?)),
            2 => Ok(ModuleIdentity::Package(self.str("package name")?)),
            3 => Ok(ModuleIdentity::File(self.path("module path")?)),
            tag => Err(CodecError::Tag {
                what: "module identity",
                tag,
            }),
        }
    }

    fn tier(&mut self) -> Result<ModuleTier, CodecError> {
        let tag = self.u8("module tier")?;
        match tag {
            1 => Ok(ModuleTier::Project),
            2 => Ok(ModuleTier::Package),
            3 => Ok(ModuleTier::SdkKit),
            4 => Ok(ModuleTier::SdkOhos),
            tag => Err(CodecError::Tag {
                what: "module tier",
                tag,
            }),
        }
    }

    fn export(&mut self) -> Result<CatalogExport, CodecError> {
        let exported_name = self.str("exported name")?;
        let local_name = self.str("local name")?;
        let kind_tag = self.u8("export kind")?;
        let kind = ItemKind::from_tag(kind_tag).ok_or(CodecError::Tag {
            what: "export kind",
            tag: kind_tag,
        })?;
        let spaces_tag = self.u8("export spaces")?;
        let spaces = SymbolSpaces::from_bits(spaces_tag).ok_or(CodecError::Tag {
            what: "export spaces",
            tag: spaces_tag,
        })?;
        let form_tag = self.u8("export form")?;
        let form = ImportForm::from_tag(form_tag).ok_or(CodecError::Tag {
            what: "export form",
            tag: form_tag,
        })?;
        let signature = if self.bool("signature present")? {
            Some(self.str("signature")?)
        } else {
            None
        };
        let path = self.path("declaration path")?;
        let name_range = self.range("declaration range")?;
        Ok(CatalogExport {
            exported_name,
            local_name,
            kind,
            spaces,
            form,
            signature,
            declaration: DeclarationSite { path, name_range },
        })
    }

    /// The payload of a framed file: magic and schema checked, checksum
    /// verified, and the reader positioned at the first payload byte.
    fn framed(bytes: &'a [u8]) -> Result<Reader<'a>, CodecError> {
        use sha2::{Digest, Sha256};
        if bytes.len() < INDEX_MAGIC.len() + 4 + 32 {
            return Err(CodecError::Truncated);
        }
        if bytes[..INDEX_MAGIC.len()] != INDEX_MAGIC {
            return Err(CodecError::Magic);
        }
        let schema = u32::from_le_bytes([
            bytes[INDEX_MAGIC.len()],
            bytes[INDEX_MAGIC.len() + 1],
            bytes[INDEX_MAGIC.len() + 2],
            bytes[INDEX_MAGIC.len() + 3],
        ]);
        if schema != INDEX_SCHEMA_VERSION {
            return Err(CodecError::Schema { found: schema });
        }
        let payload_end = bytes.len() - 32;
        let expected = &bytes[payload_end..];
        let actual = Sha256::digest(&bytes[..payload_end]);
        if actual.as_slice() != expected {
            return Err(CodecError::Checksum);
        }
        let mut reader = Reader::new(&bytes[..payload_end]);
        reader.at = INDEX_MAGIC.len() + 4;
        Ok(reader)
    }
}

/// Decode a framed manifest.
pub fn decode_manifest(bytes: &[u8]) -> Result<Manifest, CodecError> {
    let mut reader = Reader::framed(bytes)?;
    let semantics = reader.u32("semantics version")?;
    let identity = super::identity::IndexIdentity {
        schema: INDEX_SCHEMA_VERSION,
        semantics,
        build: reader.str("build identity")?,
        sdk: reader.str("sdk identity")?,
        config: reader.str("config identity")?,
        project: reader.str("project identity")?,
    };

    let files = reader.count("file count")?;
    let mut file_rows = Vec::with_capacity(files.min(1024));
    for _ in 0..files {
        file_rows.push(FileRow {
            path: reader.path("file path")?,
            content: reader.str("file content digest")?,
            config: reader.str("file config digest")?,
            surface: reader.str("file surface digest")?,
        });
    }

    let shards = reader.count("shard count")?;
    let mut shard_rows = Vec::with_capacity(shards.min(SHARD_BUCKETS + 1));
    for _ in 0..shards {
        let bucket = reader.u32("shard bucket")? as usize;
        if bucket >= SHARD_BUCKETS {
            return Err(CodecError::Bounds {
                what: "shard bucket",
            });
        }
        shard_rows.push(ShardEntry {
            bucket,
            modules: reader.count("shard modules")?,
            bytes: reader.u64("shard bytes")?,
            checksum: reader.str("shard checksum")?,
        });
    }

    let coverage = CoverageRow {
        project_files: reader.count("coverage project files")?,
        project_loaded: reader.count("coverage project loaded")?,
        sdk_packages: reader.count("coverage sdk packages")?,
        sdk_loaded: reader.count("coverage sdk loaded")?,
        packages: reader.count("coverage packages")?,
        truncated_modules: reader.count("coverage truncated")?,
        module_list_complete: reader.bool("coverage module list complete")?,
        complete: reader.bool("coverage complete")?,
        gaps: {
            let count = reader.count("coverage gap count")?;
            let mut gaps = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                gaps.push(reader.str("coverage gap")?);
            }
            gaps
        },
    };

    let stats = IndexStats {
        files: reader.count("stats files")?,
        modules: reader.count("stats modules")?,
        declarations: reader.count("stats declarations")?,
        edges: reader.count("stats edges")?,
        shards: reader.count("stats shards")?,
        shard_bytes: reader.u64("stats shard bytes")?,
        reexport_cycles: reader.count("stats reexport cycles")?,
        members: reader.count("stats members")?,
        heritage_edges: reader.count("stats heritage edges")?,
        unresolved_member_owners: reader.count("stats unresolved member owners")?,
        posting_rows: reader.count("stats posting rows")?,
    };

    Ok(Manifest {
        identity,
        files: file_rows,
        shards: shard_rows,
        coverage,
        stats,
    })
}

/// Decode a framed shard.
pub fn decode_shard(bytes: &[u8]) -> Result<Vec<ModuleRow>, CodecError> {
    let mut reader = Reader::framed(bytes)?;
    let modules = reader.count("module count")?;
    let mut rows = Vec::with_capacity(modules.min(1024));
    for _ in 0..modules {
        let target = reader.path("module target")?;
        let uri = reader.str("module uri")?;
        let identity = reader.identity()?;
        let tier = reader.tier()?;
        let entry_specifier = if reader.bool("entry specifier present")? {
            Some(reader.str("entry specifier")?)
        } else {
            None
        };
        let complete = reader.bool("module complete")?;
        let exports = {
            let count = reader.count("export count")?;
            let mut exports = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                exports.push(reader.export()?);
            }
            exports
        };
        let members = {
            let count = reader.count("member count")?;
            let mut members = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let owner_path = reader.path("member owner path")?;
                let owner_start = reader.u32("member owner start")?;
                let owner_end = reader.u32("member owner end")?;
                if owner_end < owner_start {
                    return Err(CodecError::Bounds {
                        what: "member owner range",
                    });
                }
                let name = reader.str("member name")?;
                let kind_tag = reader.u8("member kind")?;
                let kind = ItemKind::from_tag(kind_tag).ok_or(CodecError::Tag {
                    what: "member kind",
                    tag: kind_tag,
                })?;
                members.push(MemberRow {
                    owner_path,
                    owner_start,
                    owner_end,
                    name,
                    kind,
                });
            }
            members
        };
        let heritage = {
            let count = reader.count("heritage count")?;
            let mut heritage = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let owner_path = reader.path("heritage owner path")?;
                let owner_start = reader.u32("heritage owner start")?;
                let owner_end = reader.u32("heritage owner end")?;
                if owner_end < owner_start {
                    return Err(CodecError::Bounds {
                        what: "heritage owner range",
                    });
                }
                let relation_tag = reader.u8("heritage relation")?;
                let relation = HeritageRelation::from_tag(relation_tag).ok_or(CodecError::Tag {
                    what: "heritage relation",
                    tag: relation_tag,
                })?;
                let name = reader.str("heritage name")?;
                let target = reader.str("heritage target")?;
                heritage.push(HeritageRow {
                    owner_path,
                    owner_start,
                    owner_end,
                    relation,
                    name,
                    target,
                });
            }
            heritage
        };
        let consumed = {
            let count = reader.count("consumed count")?;
            let mut consumed = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let path = reader.path("consumed path")?;
                let digest = reader.str("consumed digest")?;
                consumed.push((path, digest));
            }
            consumed
        };
        let postings = {
            let count = reader.count("posting count")?;
            let mut postings = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let declaration_path = reader.path("posting declaration path")?;
                let declaration_start = reader.u32("posting declaration start")?;
                let declaration_end = reader.u32("posting declaration end")?;
                if declaration_end < declaration_start {
                    return Err(CodecError::Bounds {
                        what: "posting declaration range",
                    });
                }
                let declaration_name = reader.str("posting declaration name")?;
                let start = reader.u32("posting start")?;
                let end = reader.u32("posting end")?;
                if end < start {
                    return Err(CodecError::Bounds {
                        what: "posting range",
                    });
                }
                let text = reader.str("posting text")?;
                let binding = reader.bool("posting binding")?;
                postings.push(PostingRow {
                    declaration_path,
                    declaration_start,
                    declaration_end,
                    declaration_name,
                    start,
                    end,
                    text,
                    binding,
                });
            }
            postings
        };
        rows.push(ModuleRow {
            target,
            uri,
            identity,
            tier,
            entry_specifier,
            complete,
            exports,
            members,
            heritage,
            postings,
            consumed,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export(name: &str) -> CatalogExport {
        CatalogExport {
            exported_name: name.to_owned(),
            local_name: name.to_owned(),
            kind: ItemKind::Class,
            spaces: SymbolSpaces::VALUE,
            form: ImportForm::Named,
            signature: Some(format!("class {name}")),
            declaration: DeclarationSite {
                path: PathBuf::from("/p/a.ets"),
                name_range: TextRange::new(3.into(), 7.into()),
            },
        }
    }

    fn module(name: &str) -> ModuleRow {
        ModuleRow {
            target: PathBuf::from(format!("/p/{name}.ets")),
            uri: format!("file:///p/{name}.ets"),
            identity: ModuleIdentity::File(PathBuf::from(format!("/p/{name}.ets"))),
            tier: ModuleTier::Project,
            entry_specifier: None,
            complete: true,
            exports: vec![export(name)],
            members: vec![MemberRow {
                owner_path: PathBuf::from(format!("/p/{name}.ets")),
                owner_start: 10,
                owner_end: 20,
                name: "field".to_owned(),
                kind: ItemKind::Field,
            }],
            heritage: vec![HeritageRow {
                owner_path: PathBuf::from(format!("/p/{name}.ets")),
                owner_start: 10,
                owner_end: 20,
                relation: HeritageRelation::Extends,
                name: "Base".to_owned(),
                target: "Base<string>".to_owned(),
            }],
            postings: vec![PostingRow {
                declaration_path: PathBuf::from("/p/decl.ets"),
                declaration_start: 30,
                declaration_end: 34,
                declaration_name: "Pick".to_owned(),
                start: 40,
                end: 44,
                text: "PickAlias".to_owned(),
                binding: name == "a",
            }],
            consumed: vec![(PathBuf::from(format!("/p/{name}.ets")), "abc".to_owned())],
        }
    }

    #[test]
    fn a_shard_round_trips_exactly() {
        let rows = vec![module("a"), module("b")];
        let framed = frame(&encode_shard(&rows));
        assert_eq!(decode_shard(&framed).expect("decode"), rows);
    }

    #[test]
    fn a_manifest_round_trips_exactly() {
        let manifest = Manifest {
            identity: super::super::identity::IndexIdentity {
                schema: INDEX_SCHEMA_VERSION,
                semantics: super::super::identity::INDEX_SEMANTICS_VERSION,
                build: "arkts-lsp 0.0.1".to_owned(),
                sdk: "sdk".to_owned(),
                config: "config".to_owned(),
                project: "project".to_owned(),
            },
            files: vec![FileRow {
                path: PathBuf::from("/p/a.ets"),
                content: "c".to_owned(),
                config: "k".to_owned(),
                surface: "s".to_owned(),
            }],
            shards: vec![ShardEntry {
                bucket: 3,
                modules: 2,
                bytes: 128,
                checksum: "sum".to_owned(),
            }],
            coverage: CoverageRow {
                project_files: 1,
                project_loaded: 1,
                sdk_packages: 2,
                sdk_loaded: 1,
                packages: 0,
                truncated_modules: 0,
                module_list_complete: true,
                complete: false,
                gaps: vec!["SdkPackageUnpublished(@ohos.x)".to_owned()],
            },
            stats: IndexStats {
                files: 1,
                modules: 2,
                declarations: 2,
                edges: 1,
                shards: 1,
                shard_bytes: 128,
                reexport_cycles: 3,
                members: 4,
                heritage_edges: 5,
                unresolved_member_owners: 6,
                posting_rows: 7,
            },
        };
        let framed = frame(&encode_manifest(&manifest));
        assert_eq!(decode_manifest(&framed).expect("decode"), manifest);
    }

    #[test]
    fn a_corrupt_file_is_refused_and_never_decoded() {
        let framed = frame(&encode_shard(&[module("a")]));

        let mut bad_magic = framed.clone();
        bad_magic[0] = b'X';
        assert_eq!(decode_shard(&bad_magic), Err(CodecError::Magic));

        let mut bad_schema = framed.clone();
        bad_schema[INDEX_MAGIC.len()] = 99;
        assert_eq!(
            decode_shard(&bad_schema),
            Err(CodecError::Schema { found: 99 })
        );

        let mut flipped = framed.clone();
        let at = INDEX_MAGIC.len() + 4 + 1;
        flipped[at] ^= 0xff;
        assert_eq!(decode_shard(&flipped), Err(CodecError::Checksum));

        // A file cut short no longer carries the checksum it was framed with,
        // so the truncation is caught by the checksum; a file too short to hold
        // a frame at all is `Truncated`.
        let truncated = &framed[..framed.len() - 8];
        assert_eq!(decode_shard(truncated), Err(CodecError::Checksum));
        assert_eq!(decode_shard(&framed[..8]), Err(CodecError::Truncated));
    }

    #[test]
    fn a_bounds_prefix_is_refused_before_it_can_size_anything() {
        // A hand-built payload whose string length points past the end: the
        // reader must refuse rather than allocate or panic.
        let mut payload = Vec::new();
        put_str(&mut payload, "build");
        put_str(&mut payload, "sdk");
        put_str(&mut payload, "config");
        put_str(&mut payload, "project");
        put_u32(&mut payload, 1); // one file row
        put_u32(&mut payload, 0xffff_ffff); // its path length is absurd
        let framed = frame(&payload);
        assert!(matches!(
            decode_manifest(&framed),
            Err(CodecError::Bounds { .. } | CodecError::Utf8 { .. })
        ));
    }

    #[test]
    fn an_unknown_tag_is_refused() {
        let mut payload = Vec::new();
        put_count(&mut payload, 1);
        put_path(&mut payload, std::path::Path::new("/p/a.ets"));
        put_str(&mut payload, "file:///p/a.ets");
        put_u8(&mut payload, 9); // unknown identity tag
        let framed = frame(&payload);
        assert_eq!(
            decode_shard(&framed),
            Err(CodecError::Tag {
                what: "module identity",
                tag: 9
            })
        );
    }

    #[test]
    fn the_bucket_partition_is_stable_and_bounded() {
        assert_eq!(
            bucket_of(std::path::Path::new("/p/a.ets")),
            bucket_of(std::path::Path::new("/p/a.ets"))
        );
        assert!(bucket_of(std::path::Path::new("/p/a.ets")) < SHARD_BUCKETS);
        assert!(bucket_of(std::path::Path::new("/p/b.ets")) < SHARD_BUCKETS);
    }
}
