//! Reading Rust source as *code*.
//!
//! A structural guard scans sources for shapes (`lex(`, `lsp_types`, an import
//! of this harness, a redefined driver, a `pub` item). A raw text scan also
//! sees those shapes in prose, in a doc comment that quotes the forbidden call,
//! in a fixture string, and in an in-file `#[cfg(test)]` module — the three
//! false-positive families every guard in this repository has had to answer.
//!
//! [`blank_tests_and_comments`] is the single normalizer they run first:
//! comments, string/char/raw-string bodies and `#[cfg(test)]`-attributed
//! constructs become spaces while newlines are kept, so a scanner works on text
//! whose *lines* still correspond to the file's lines.
//!
//! # Contract (what this can honestly claim)
//!
//! - **Line-preserving**: the result has exactly the newline count of the
//!   input, so a line number a scan reports is the file's line number.
//! - **Verbatim outside blanked regions**: indentation and code are unchanged;
//!   only the covered bytes become spaces.
//! - **Blanked**: the text of `//` comments, `/* */` comments, `"…"` strings,
//!   `r"…"`/`r#"…"#` raw strings, `'…'` char literals, and every construct
//!   carrying `#[cfg(test)]`. An item (a module, a function, a `const`, an
//!   `impl`, …) is blanked through its block or its `;`; a struct field, enum
//!   variant, struct-literal field, match arm or statement is blanked only
//!   through its own `,`/`;`, its own block, or up to its enclosing `}`, so the
//!   statement or item that follows it stays visible. An `if`/`else` chain is
//!   one statement and keeps every `else` branch.
//! - **Lexical, not a parser**: a brace or a quote produced by a macro is not
//!   modelled; `#[cfg(test)]` must be spelled exactly (no `cfg(all(test,…))`).
//!   A lifetime is not a char literal: its apostrophe is blanked like a lone
//!   quote and the identifier after it stays (`&'a str` → `& a str`), which is
//!   harmless for the shapes the guards look for.
//!
//! The harness owns the one implementation, so the guards cannot drift apart.
//!
//! # The shared read cache
//!
//! [`source_code`] is [`blank_tests_and_comments`] plus a process-wide cache
//! keyed by the file's path and its `(length, modification time)` stamp. The
//! structural gates call it instead of `fs::read_to_string` followed by a
//! normalization, so one test binary reads each `src/**` file once however many
//! gates ask for it, and normalizes it once when a gate asks for the normalized
//! form; a second request for an unchanged file returns the same [`Arc`] and
//! does no work.
//!
//! The reuse is per **process**. `cargo test` runs every `#[test]` binary as its
//! own process, so the sharing is per target (`api_ledger`, `structure_guard`,
//! …) and there is no cross-binary sharing; nothing here claims a whole run
//! scans once.
//!
//! Invalidation is by stamp, not by a time window: length and modification time
//! are read on every request, and a changed/appeared/disappeared file is read
//! again; a directory walk is never cached, and there is no `sleep`, watcher or
//! TTL. Without a platform modification time the stamp degrades to the length
//! alone, so the blind spot is a same-length edit inside one timestamp tick; a
//! consumer that edits a file in-process must call [`source_code`] again and
//! expect a different [`Arc`].

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// The source with every comment, string body and `#[cfg(test)]` construct
/// blanked out; newlines are kept so the result can still be read line by line.
///
/// See the module docs for the contract and its limits.
pub fn blank_tests_and_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    while index < bytes.len() {
        if source[index..].starts_with("#[cfg(test)]") {
            let end = attributed_item_end(source, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if source[index..].starts_with("//") {
            let end = source[index..]
                .find('\n')
                .map_or(bytes.len(), |offset| index + offset);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if source[index..].starts_with("/*") {
            let end = source[index + 2..]
                .find("*/")
                .map_or(bytes.len(), |offset| index + 2 + offset + 2);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if bytes[index] == b'"' {
            let end = skip_quoted(bytes, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if bytes[index] == b'\'' {
            let end = skip_char(bytes, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if bytes[index] == b'r' && is_raw_string_start(bytes, index) {
            let end = skip_raw_string(bytes, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        let character = source[index..].chars().next().expect("char boundary");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// Blank `bytes[start..end]`, keeping newlines so line numbers survive.
fn blank_into(out: &mut String, bytes: &[u8], start: usize, end: usize) {
    for byte in &bytes[start..end] {
        out.push(if *byte == b'\n' { '\n' } else { ' ' });
    }
}

/// The keywords that begin an item, after any attributes and visibility.
const ITEM_KEYWORDS: [&str; 16] = [
    "fn",
    "struct",
    "enum",
    "trait",
    "impl",
    "mod",
    "const",
    "static",
    "type",
    "use",
    "union",
    "unsafe",
    "async",
    "extern",
    "macro",
    "macro_rules",
];

/// The byte just past the construct the `#[cfg(test)]` attribute at `start`
/// decorates.
///
/// Only a construct that **is** an item (or another attribute plus an item) is
/// blanked through its block or `;`. A `#[cfg(test)]` on a struct field, enum
/// variant, struct-literal field, match arm or statement decorates something
/// that ends at its own `,`/`;`/enclosing `}`; seeking the next `{` from there
/// is what swallowed the *following* item whole — `host.rs`'s
/// `pub enum PublicationState` and `pub fn with_load_budget`, and
/// `cancel.rs`'s `pub fn is_cancelled` with its production branches.
fn attributed_item_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut cursor = start + "#[cfg(test)]".len();
    if starts_an_item(bytes, cursor) {
        while cursor < bytes.len() && bytes[cursor] != b'{' && bytes[cursor] != b';' {
            cursor += 1;
        }
        return match bytes.get(cursor) {
            Some(b'{') => match_brace(bytes, cursor),
            Some(b';') => cursor + 1,
            _ => bytes.len(),
        };
    }
    non_item_end(bytes, cursor)
}

/// Whether the tokens starting at `cursor` begin an item.
///
/// More attributes (`#[derive(…)]`, a doc comment) and a `pub`/`pub(crate)`
/// visibility prefix are skipped first, so `#[cfg(test)] #[derive(Debug)]
/// struct …` stays an item while `#[cfg(test)] pub(crate) field: T,` is
/// recognised as the field it is.
fn starts_an_item(bytes: &[u8], mut cursor: usize) -> bool {
    loop {
        cursor = skip_trivia(bytes, cursor);
        if bytes.get(cursor) != Some(&b'#') {
            break;
        }
        cursor = skip_attribute(bytes, cursor);
    }
    let Some(word) = word_at(bytes, cursor) else {
        return false;
    };
    if word != "pub" {
        // A macro invocation (`thread_local! { … }`, `cfg_if! { … }`) is an
        // item or statement that owns a block; its `!` is what says so. A
        // field, variant or arm never carries a leading identifier + `!`.
        // `!=` is a comparison, not a macro call.
        let after = skip_trivia(bytes, cursor + word.len());
        let macro_call = bytes.get(after) == Some(&b'!') && bytes.get(after + 1) != Some(&b'=');
        return ITEM_KEYWORDS.contains(&word) || macro_call;
    }
    cursor += word.len();
    cursor = skip_trivia(bytes, cursor);
    if bytes.get(cursor) == Some(&b'(') {
        cursor = skip_balanced(bytes, cursor, b'(', b')');
        cursor = skip_trivia(bytes, cursor);
    }
    word_at(bytes, cursor).is_some_and(|word| ITEM_KEYWORDS.contains(&word))
}

/// The byte just past the non-item construct (field, variant, match arm or
/// statement) starting at `cursor`: its own `;`, the close of its own block,
/// or the position of the enclosing `}` / separating `,` when it has neither.
///
/// Stopping at a construct's own block is what keeps `#[cfg(test)] if cond { … }`
/// from continuing into the **next** statement and blanking it: only a
/// following `else` belongs to the same `if`/`else` chain.
fn non_item_end(bytes: &[u8], start: usize) -> usize {
    let mut cursor = start;
    let mut depth = 0usize;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'(' | b'[' | b'{' => {
                depth += 1;
                cursor += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                cursor += 1;
            }
            b'}' => {
                if depth == 0 {
                    return cursor;
                }
                depth -= 1;
                cursor += 1;
                if depth == 0 {
                    let next = skip_trivia(bytes, cursor);
                    if word_at(bytes, next) == Some("else") {
                        cursor = next + "else".len();
                        continue;
                    }
                    return cursor;
                }
            }
            // A comma separates the construct from the next list element; it is
            // not part of what the attribute decorates.
            b',' if depth == 0 => return cursor,
            b';' if depth == 0 => return cursor + 1,
            b'"' => cursor = skip_quoted(bytes, cursor),
            b'\'' => cursor = skip_char(bytes, cursor),
            b'r' if is_raw_string_start(bytes, cursor) => cursor = skip_raw_string(bytes, cursor),
            b'/' if bytes.get(cursor + 1) == Some(&b'/') => {
                while cursor < bytes.len() && bytes[cursor] != b'\n' {
                    cursor += 1;
                }
            }
            b'/' if bytes.get(cursor + 1) == Some(&b'*') => {
                cursor += 2;
                while cursor + 1 < bytes.len()
                    && !(bytes[cursor] == b'*' && bytes[cursor + 1] == b'/')
                {
                    cursor += 1;
                }
                cursor = (cursor + 2).min(bytes.len());
            }
            _ => cursor += 1,
        }
    }
    bytes.len()
}

/// The first non-trivia byte at or after `cursor` (whitespace and comments
/// skipped).
fn skip_trivia(bytes: &[u8], mut cursor: usize) -> usize {
    loop {
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if bytes.get(cursor) == Some(&b'/') && bytes.get(cursor + 1) == Some(&b'/') {
            while cursor < bytes.len() && bytes[cursor] != b'\n' {
                cursor += 1;
            }
            continue;
        }
        if bytes.get(cursor) == Some(&b'/') && bytes.get(cursor + 1) == Some(&b'*') {
            cursor += 2;
            while cursor + 1 < bytes.len() && !(bytes[cursor] == b'*' && bytes[cursor + 1] == b'/')
            {
                cursor += 1;
            }
            cursor = (cursor + 2).min(bytes.len());
            continue;
        }
        return cursor;
    }
}

/// The byte just past the whole-word identifier at `cursor`, if any.
fn word_at(bytes: &[u8], cursor: usize) -> Option<&str> {
    let first = bytes.get(cursor)?;
    if !(*first == b'_' || first.is_ascii_alphanumeric()) {
        return None;
    }
    let mut end = cursor;
    while end < bytes.len() && (bytes[end] == b'_' || bytes[end].is_ascii_alphanumeric()) {
        end += 1;
    }
    std::str::from_utf8(&bytes[cursor..end]).ok()
}

/// The byte just past the attribute (`#[…]` or `#![…]`) at `#`.
fn skip_attribute(bytes: &[u8], hash: usize) -> usize {
    let mut cursor = hash + 1;
    if bytes.get(cursor) == Some(&b'!') {
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'[') {
        return cursor;
    }
    skip_balanced(bytes, cursor, b'[', b']')
}

/// The byte just past the bracket matching `open`, which opens with `opening`
/// and closes with `closing`; strings, chars and raw strings are skipped so a
/// bracket inside them does not count.
fn skip_balanced(bytes: &[u8], open: usize, opening: u8, closing: u8) -> usize {
    let mut depth = 0usize;
    let mut cursor = open;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte == opening {
            depth += 1;
            cursor += 1;
        } else if byte == closing {
            depth -= 1;
            cursor += 1;
            if depth == 0 {
                return cursor;
            }
        } else {
            match byte {
                b'"' => cursor = skip_quoted(bytes, cursor),
                b'\'' => cursor = skip_char(bytes, cursor),
                b'r' if is_raw_string_start(bytes, cursor) => {
                    cursor = skip_raw_string(bytes, cursor)
                }
                _ => cursor += 1,
            }
        }
    }
    bytes.len()
}

/// The byte just past the `}` matching the `{` at `open`.
fn match_brace(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
                if depth == 0 {
                    return index;
                }
            }
            b'"' => index = skip_quoted(bytes, index),
            b'\'' => index = skip_char(bytes, index),
            b'r' if is_raw_string_start(bytes, index) => index = skip_raw_string(bytes, index),
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

fn skip_quoted(bytes: &[u8], open: usize) -> usize {
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The byte after a char literal at `index`, or `index + 1` for a lifetime.
fn skip_char(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index + 1;
    if bytes.get(cursor) == Some(&b'\\') {
        cursor += 2;
        return if bytes.get(cursor) == Some(&b'\'') {
            cursor + 1
        } else {
            index + 1
        };
    }
    while cursor < bytes.len() && !bytes[cursor].is_ascii() {
        cursor += 1;
    }
    cursor += 1;
    if bytes.get(cursor) == Some(&b'\'') {
        cursor + 1
    } else {
        index + 1
    }
}

fn is_raw_string_start(bytes: &[u8], index: usize) -> bool {
    if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_') {
        return false;
    }
    let mut cursor = index + 1;
    while bytes.get(cursor) == Some(&b'#') {
        cursor += 1;
    }
    bytes.get(cursor) == Some(&b'"')
}

fn skip_raw_string(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index + 1;
    let mut hashes = 0usize;
    while bytes.get(cursor) == Some(&b'#') {
        hashes += 1;
        cursor += 1;
    }
    cursor += 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"' {
            let mut closing = 0usize;
            while closing < hashes && bytes.get(cursor + 1 + closing) == Some(&b'#') {
                closing += 1;
            }
            if closing == hashes {
                return cursor + 1 + hashes;
            }
        }
        cursor += 1;
    }
    bytes.len()
}

// ---------------------------------------------------------------- shared cache

/// One source file as the shared cache holds it: the text on disk and the
/// normalized form [`blank_tests_and_comments`] produces from it.
///
/// The raw text and its normalized form are owned by the [`Arc`] the cache
/// hands out, so a caller keeps the read alive without copying it. The cache
/// holds one copy of each form per file a process reads; the gates read
/// `src/**`, `tests/**`, `examples/**` and the harness, so the ceiling is those
/// trees, not the number of gates that ask.
pub struct SourceCode {
    raw: String,
    code: OnceLock<String>,
}

impl SourceCode {
    /// The file exactly as it is on disk.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// [`raw`](Self::raw) with comments, string bodies and `#[cfg(test)]`
    /// constructs blanked by [`blank_tests_and_comments`].
    ///
    /// The normalization is computed on first use and kept with the read, so a
    /// gate that only wants the raw text never pays for it and a later gate
    /// that wants the code receives the same `&str`.
    pub fn code(&self) -> &str {
        // `OnceLock::get_or_init` runs the initializer exactly once and blocks
        // the other callers until it finishes, so no separate lock is needed:
        // concurrent gates on the same file cannot both normalize it.
        self.code.get_or_init(|| {
            NORMALIZATIONS.fetch_add(1, Ordering::Relaxed);
            blank_tests_and_comments(&self.raw)
        })
    }
}

/// The stamp a file was read at, and the text that read produced.
struct Entry {
    len: u64,
    modified: Option<SystemTime>,
    source: Arc<SourceCode>,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Entry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

static LOADS: AtomicUsize = AtomicUsize::new(0);
static NORMALIZATIONS: AtomicUsize = AtomicUsize::new(0);

/// How many times this process actually read a file.
///
/// A repeated request for an unchanged file does not move this counter. It is
/// the measured quantity behind "one scan per test binary" claim,
/// so a regression that stops reusing the cache shows up here rather than only
/// in wall clock.
pub fn scan_loads() -> usize {
    LOADS.load(Ordering::Relaxed)
}

/// How many times this process actually normalized a file.
///
/// A gate that only reads [`SourceCode::raw`] never moves this counter, and a
/// second request for the code of an unchanged file does not move it either.
pub fn scan_normalizations() -> usize {
    NORMALIZATIONS.load(Ordering::Relaxed)
}

/// The text of `path`, read once while the file is unchanged and normalized on
/// first [`SourceCode::code`] request.
///
/// The cache is keyed by the path spelling the caller passes and revalidated on
/// every call against the file's `(length, modification time)` stamp: an edited,
/// added or removed file is read again rather than answered from the cache.
/// When the platform reports no modification time, the stamp is the length
/// alone and only a length change is detected. There is no time window and no
/// invalidation call, and a directory walk is never cached. See the module docs
/// for the other documented blind spot.
///
/// # Errors
///
/// The errors of [`fs::metadata`] and [`fs::read_to_string`]: a missing file, a
/// directory, a permission failure, or content that is not UTF-8. A failed read
/// never leaves text behind to answer a later call.
pub fn source_code(path: &Path) -> io::Result<Arc<SourceCode>> {
    let metadata = fs::metadata(path)?;
    let len = metadata.len();
    let modified = metadata.modified().ok();
    let mut entries = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(entry) = entries.get(path)
        && entry.len == len
        && entry.modified == modified
    {
        return Ok(Arc::clone(&entry.source));
    }
    // The lock covers the read so two threads cannot read the same file twice;
    // the first read of a tree is serialized, every later one is a lookup.
    let raw = fs::read_to_string(path)?;
    LOADS.fetch_add(1, Ordering::Relaxed);
    let source = Arc::new(SourceCode {
        raw,
        code: OnceLock::new(),
    });
    entries.insert(
        path.to_path_buf(),
        Entry {
            len,
            modified,
            source: Arc::clone(&source),
        },
    );
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path in a fresh scratch directory; the directory removes itself when
    /// the returned handle drops, including on a failing assertion.
    fn scratch(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join(name);
        (dir, path)
    }

    /// Serializes the assertions on [`scan_loads`] and [`scan_normalizations`],
    /// process-wide counters, so a parallel test's reads cannot move them
    /// between two measurements.
    fn counter_guard() -> std::sync::MutexGuard<'static, ()> {
        static COUNTER: Mutex<()> = Mutex::new(());
        COUNTER.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// The blanked source, split the way a scan reads it.
    fn lines(source: &str) -> Vec<String> {
        blank_tests_and_comments(source)
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn the_shared_read_is_reused_and_a_change_is_revalidated() {
        let _serialized = counter_guard();
        let (_dir, path) = scratch("sample.rs");
        fs::write(&path, "fn one() {} // prose\n").expect("write the source");
        let first = source_code(&path).expect("read the source");
        assert_eq!(first.raw(), "fn one() {} // prose\n");
        assert_eq!(first.code(), blank_tests_and_comments(first.raw()));
        let second = source_code(&path).expect("read the source again");
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged file must be served from the cache"
        );
        // A longer body changes the stamp and the answer: the cache must read
        // again rather than answer the first read.
        fs::write(&path, "fn one() {}\nfn two() {} // still prose\n").expect("rewrite the source");
        let changed = source_code(&path).expect("read the changed source");
        assert!(
            !Arc::ptr_eq(&first, &changed),
            "a changed file must not be answered from the cache"
        );
        assert!(changed.code().contains("fn two()"));
        assert!(
            !changed.code().contains("still prose"),
            "the changed file is normalized again, not just re-read: {:?}",
            changed.code()
        );
    }

    #[test]
    fn a_removed_or_unreadable_file_never_answers_from_the_cache() {
        let _serialized = counter_guard();
        let (_dir, path) = scratch("gone.rs");
        fs::write(&path, "fn one() {}\n").expect("write the source");
        source_code(&path).expect("read the source");
        fs::remove_file(&path).expect("remove the source");
        assert!(
            source_code(&path).is_err(),
            "a removed file must be an error, not the cached text"
        );
        fs::write(&path, [0xff_u8, 0xfe]).expect("write non-UTF-8 bytes");
        assert!(
            source_code(&path).is_err(),
            "non-UTF-8 content is a read error"
        );
        assert!(
            source_code(&path).is_err(),
            "a failed read must not leave text behind for the next call"
        );
    }

    #[test]
    fn the_cache_is_keyed_by_path_not_content() {
        let _serialized = counter_guard();
        let (_dir, first) = scratch("first.rs");
        let second = first.with_file_name("second.rs");
        fs::write(&first, "fn same() {}\n").expect("write the first file");
        fs::write(&second, "fn same() {}\n").expect("write the second file");
        let a = source_code(&first).expect("read the first file");
        let b = source_code(&second).expect("read the second file");
        assert!(
            !Arc::ptr_eq(&a, &b),
            "two paths are two entries even when the bodies are identical"
        );
        assert_eq!(a.code(), b.code());
    }

    #[test]
    fn the_load_counter_counts_the_first_read_only() {
        let _serialized = counter_guard();
        let (_dir, path) = scratch("counted.rs");
        fs::write(&path, "fn one() {}\n").expect("write the source");
        let before = scan_loads();
        source_code(&path).expect("first read");
        assert_eq!(scan_loads(), before + 1, "the first read is one load");
        source_code(&path).expect("second read");
        assert_eq!(
            scan_loads(),
            before + 1,
            "an unchanged file adds no load to the process count"
        );
        fs::write(&path, "fn one() {}\nfn two() {}\n").expect("rewrite the source");
        source_code(&path).expect("third read");
        assert_eq!(
            scan_loads(),
            before + 2,
            "a changed file is exactly one more load"
        );
    }

    #[test]
    fn the_normalization_counter_counts_the_first_code_request_only() {
        let _serialized = counter_guard();
        let (_dir, path) = scratch("normalized.rs");
        fs::write(&path, "fn one() {} // prose\n").expect("write the source");
        let before = scan_normalizations();
        let source = source_code(&path).expect("read the source");
        assert_eq!(
            scan_normalizations(),
            before,
            "a read alone must not normalize a file nobody scans as code"
        );
        assert!(source.code().contains("fn one() {}"));
        assert_eq!(scan_normalizations(), before + 1);
        source.code();
        assert_eq!(
            scan_normalizations(),
            before + 1,
            "the same file is not normalized twice"
        );
        source_code(&path).expect("read the source again").code();
        assert_eq!(
            scan_normalizations(),
            before + 1,
            "a cached read keeps the normalized form it already computed"
        );
    }

    #[test]
    fn comments_become_spaces_and_newlines_survive() {
        let source = "// lex(text) in a line comment\n\
                      /// `lsp_types::Range` in a doc comment\n\
                      /* lsp_types in a block comment */\n\
                      fn production() { let _ = lex(text); }\n";
        let blanked = blank_tests_and_comments(source);
        assert_eq!(
            blanked.matches('\n').count(),
            source.matches('\n').count(),
            "blanking must preserve every newline: {blanked:?}"
        );
        let prose: Vec<&str> = blanked.lines().take(3).collect();
        assert!(
            prose.iter().all(|line| line.trim().is_empty()),
            "comment prose is not code: {blanked:?}"
        );
        assert!(
            blanked
                .lines()
                .nth(3)
                .is_some_and(|line| line.contains("lex(text)")),
            "the real call on line 4 must survive: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_item_is_blanked_whole() {
        let source = "fn before() {}\n\
                      #[cfg(test)]\n\
                      mod tests {\n\
                          fn fixture() {\n\
                              let text = \"} a brace in a fixture\";\n\
                              let nested = if text.is_empty() { 1 } else { 2 };\n\
                              assert_eq!(nested, 2);\n\
                          }\n\
                      }\n\
                      fn after() { let _ = true; }\n";
        let blanked = lines(source);
        assert_eq!(blanked.len(), source.lines().count());
        assert_eq!(blanked[0], "fn before() {}");
        assert!(
            !blanked.iter().any(|line| line.contains("fixture")),
            "the test module is not production code: {blanked:?}"
        );
        assert!(
            blanked.iter().any(|line| line.contains("fn after()")),
            "a brace inside the module's fixture string must not end it early: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_const_ends_at_its_semicolon() {
        let source = "#[cfg(test)]\nconst PROBE: usize = 1;\nfn after() {}\n";
        let blanked = lines(source);
        assert!(!blanked.iter().any(|line| line.contains("PROBE")));
        assert_eq!(blanked[2], "fn after() {}");
    }

    #[test]
    fn a_cfg_test_item_with_a_further_attribute_is_still_blanked_whole() {
        let source =
            "#[cfg(test)]\n#[derive(Debug)]\nstruct Probe {\n    value: u8,\n}\nfn after() {}\n";
        let blanked = lines(source);
        assert!(
            !blanked.iter().any(|line| line.contains("Probe")),
            "an attributed item is blanked through its block: {blanked:?}"
        );
        assert_eq!(blanked[5], "fn after() {}");
    }

    #[test]
    fn a_cfg_test_macro_item_ends_at_its_own_block() {
        // `thread_local! { … }` is an item, but `thread_local` is not a Rust
        // item keyword: the `!` is what says the block is the construct's own
        // scope and the following items are not part of it.
        let source = "#[cfg(test)]\nthread_local! {\n    static CALLS: Cell<usize> = const { Cell::new(0) };\n}\n\
                      pub fn after() { let _ = CALLS.with(Cell::get); }\n";
        let blanked = lines(source);
        assert!(
            !blanked[1].contains("thread_local") && !blanked[2].contains("CALLS"),
            "the macro item is blanked through its own block: {blanked:?}"
        );
        assert!(
            blanked[4].contains("pub fn after"),
            "the item after the macro block must stay visible: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_if_statement_stops_before_the_next_statement() {
        // The `if` block is the whole construct: the statement after it is not
        // part of the attribute's scope (host.rs's `publishing` shape).
        let source = "fn publishing() {\n    let published = step(self);\n    #[cfg(test)]\n    \
                      if self.torn {\n        self.torn = false;\n    }\n    \
                      self.depth -= 1;\n    published\n}\n";
        let blanked = lines(source);
        assert!(
            !blanked[3].contains("self.torn") && !blanked[4].contains("self.torn"),
            "the test-only if block is blanked: {blanked:?}"
        );
        assert!(
            blanked[6].contains("self.depth -= 1;"),
            "the production statement after the if block must survive: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_if_else_chain_keeps_every_branch_in_its_scope() {
        let source = "fn f() {\n    #[cfg(test)]\n    if a {\n        one();\n    } else if b {\n        \
                      two();\n    } else {\n        three();\n    }\n    after();\n}\n";
        let blanked = lines(source);
        assert!(
            !blanked.iter().any(|line| {
                line.contains("one()")
                    || line.contains("two()")
                    || line.contains("three()")
                    || line.contains("else")
            }),
            "the whole if/else chain is one statement and is blanked: {blanked:?}"
        );
        assert!(
            blanked[9].contains("after();"),
            "the statement after the chain must survive: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_match_loop_while_for_and_block_statements_stop_at_their_own_block() {
        let source = "fn f() {\n    #[cfg(test)]\n    match x {\n        A => 1,\n        _ => 2,\n    }\n    \
                      #[cfg(test)]\n    loop {\n        break;\n    }\n    \
                      #[cfg(test)]\n    while cond {\n        step();\n    }\n    \
                      #[cfg(test)]\n    for x in xs {\n        visit(x);\n    }\n    \
                      #[cfg(test)]\n    {\n        let block = 1;\n    }\n    after();\n}\n";
        let blanked = lines(source);
        assert!(
            !blanked.iter().any(|line| {
                line.contains("match x")
                    || line.contains("A => 1")
                    || line.contains("break;")
                    || line.contains("step();")
                    || line.contains("visit(x)")
                    || line.contains("let block = 1")
            }),
            "each block statement is blanked through its own block: {blanked:?}"
        );
        assert!(
            blanked.last().is_some_and(|line| line.contains("}")),
            "the function's own closing brace stays visible: {blanked:?}"
        );
        assert!(
            blanked.iter().any(|line| line.contains("after();")),
            "the statement after all blocks must survive: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_comparison_is_not_a_macro_call() {
        // `a != …` is a comparison: treating the `!` as a macro invocation
        // would blank only to the first block and leave `else { 2 };` behind.
        let source = "#[cfg(test)]\na != if c { 1 } else { 2 };\nfn after() {}\n";
        let blanked = lines(source);
        assert!(
            !blanked.iter().any(|line| line.contains("else")),
            "a comparison is not an item; the else branch is blanked too: {blanked:?}"
        );
        assert!(
            !blanked.iter().any(|line| line.contains(" 2 }")),
            "the else branch's expression is blanked: {blanked:?}"
        );
        assert_eq!(blanked[2], "fn after() {}");
    }

    #[test]
    fn a_cfg_test_field_blanks_itself_without_swallowing_the_next_item() {
        let source = "struct Host {\n    a: u32,\n    #[cfg(test)]\n    torn: bool,\n}\n\n\
                      pub enum State {\n    Committed,\n}\n";
        let blanked = blank_tests_and_comments(source);
        assert_eq!(blanked.len(), source.len(), "blanks keep byte positions");
        assert!(
            !blanked.contains("torn"),
            "the field is blanked: {blanked:?}"
        );
        assert!(
            blanked.contains("pub enum State"),
            "the enum after the field must stay visible: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_literal_field_blanks_itself_without_swallowing_the_next_item() {
        let source = "fn build() -> Host {\n    Host {\n        #[cfg(test)]\n        torn: false,\n    }\n}\n\n\
                      pub fn after() {}\n";
        let blanked = blank_tests_and_comments(source);
        assert_eq!(blanked.len(), source.len(), "blanks keep byte positions");
        assert!(
            !blanked.contains("torn"),
            "the field is blanked: {blanked:?}"
        );
        assert!(
            blanked.contains("pub fn after"),
            "the function after the literal must stay visible: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_variant_blanks_itself_without_swallowing_the_next_item() {
        let source =
            "enum Flag {\n    Shared,\n    #[cfg(test)]\n    Counting,\n}\n\npub fn after() {}\n";
        let blanked = blank_tests_and_comments(source);
        assert_eq!(blanked.len(), source.len(), "blanks keep byte positions");
        assert!(
            !blanked.contains("Counting"),
            "the variant is blanked: {blanked:?}"
        );
        assert!(
            blanked.contains("pub fn after"),
            "the function after the enum must stay visible: {blanked:?}"
        );
    }

    #[test]
    fn a_cfg_test_match_arm_blanks_itself_without_swallowing_the_next_item() {
        let source = "fn read(flag: Flag) -> bool {\n    match flag {\n        Flag::Shared => true,\n        \
                      #[cfg(test)]\n        Flag::Counting => { let _ = 1; false }\n    }\n}\n\n\
                      pub fn after() {}\n";
        let blanked = blank_tests_and_comments(source);
        assert_eq!(blanked.len(), source.len(), "blanks keep byte positions");
        assert!(
            !blanked.contains("Counting"),
            "the match arm is blanked: {blanked:?}"
        );
        assert!(
            blanked.contains("Flag::Shared => true"),
            "the production arm must stay visible: {blanked:?}"
        );
        assert!(
            blanked.contains("pub fn after"),
            "the function after the match must stay visible: {blanked:?}"
        );
    }

    #[test]
    fn strings_and_raw_strings_are_blanked() {
        let source = "let plain = \"lex(text) and lsp_types\";\n\
                      let raw = r#\"a \"quote\" and a } brace\"#;\n\
                      let hashed = r##\"\"# still inside\"##;\n\
                      fn production() {}\n";
        let blanked = blank_tests_and_comments(source);
        assert!(!blanked.contains("lex(text)"), "{blanked:?}");
        assert!(!blanked.contains("lsp_types"), "{blanked:?}");
        assert!(!blanked.contains("still inside"), "{blanked:?}");
        assert!(
            blanked
                .lines()
                .nth(3)
                .is_some_and(|line| line.contains("fn production()")),
            "raw-string hashes must not swallow the next lines: {blanked:?}"
        );
    }

    #[test]
    fn char_literals_do_not_close_a_module_and_lifetimes_keep_their_name() {
        let source = "#[cfg(test)]\nmod tests {\n    const CLOSE: char = '}';\n    const SLASH: char = '\\\\';\n}\n\
                      fn borrows<'a>(value: &'a str) -> &'a str { value }\n";
        let blanked = lines(source);
        assert_eq!(blanked.len(), source.lines().count());
        assert!(
            !blanked.iter().any(|line| line.contains("CLOSE")),
            "a `'}}'` char literal must not close the module early: {blanked:?}"
        );
        assert!(
            blanked
                .iter()
                .any(|line| line.contains("fn borrows< a>(value: & a str) -> & a str { value }")),
            "a lifetime's apostrophe is blanked and the identifier stays: {blanked:?}"
        );
    }

    #[test]
    fn an_unterminated_block_comment_blanks_to_the_end() {
        let source = "fn before() {}\n/* never closed\nfn after() {}\n";
        let blanked = lines(source);
        assert_eq!(blanked[0], "fn before() {}");
        assert!(!blanked.iter().any(|line| line.contains("fn after()")));
    }

    #[test]
    fn code_outside_the_blanked_regions_is_verbatim() {
        let source = "fn production() -> usize {\n    let offset = 1; // a note\n    offset\n}\n";
        let blanked = blank_tests_and_comments(source);
        assert_eq!(
            blanked.len(),
            source.len(),
            "every blanked byte becomes one space, so positions (and line lengths) survive"
        );
        let blanked = lines(source);
        assert_eq!(blanked[0], "fn production() -> usize {");
        assert_eq!(blanked[1].trim_end(), "    let offset = 1;");
        assert_eq!(blanked[2], "    offset");
        assert_eq!(blanked[3], "}");
    }
}
