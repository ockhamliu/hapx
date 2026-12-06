//! A minimal, bounded reader for the one place a verified schema hides: a
//! member inside a ZIP/JAR of the installed toolchain.
//!
//! # Why not a ZIP crate
//!
//! This reader performs exactly one job — find a named member in a JAR, read it,
//! and inflate it under a byte budget — and it has to refuse anything it does
//! not fully understand. Adding a general-purpose archive crate would bring a
//! much larger surface (encryption, ZIP64, spanning, symlinks, huge entry
//! counts) into the query path's *loader*, most of which we would have to
//! disable anyway. The format subset needed is small and is written out below.
//!
//! # What is supported, and what is refused on purpose
//!
//! * Stored (method 0) and deflated (method 8) members.
//! * **Refused:** ZIP64 sentinels (`0xFFFF`/`0xFFFFFFFF`), encrypted entries,
//!   unsupported compression methods, a member larger than the caller's budget,
//!   any decompression that overruns that budget, and a member name the
//!   central directory lists more than once. Each refusal is an
//!   `Err(String)` naming the reason; nothing is truncated silently.
//!
//! The duplicate refusal is not pedantry: the recorded SHA-256 is the only
//! thing that makes an answer verified, and an archive that lists one member
//! name twice does not say *which* bytes the adapter verified. Answering from
//! the first of two same-named members while claiming a verified identity is
//! exactly the confidently-wrong answer the adapter bans, so the ambiguity is
//! an error the loader reports against that role.
//!
//! Every offset is bounds-checked against the buffer before it is read, so a
//! corrupt or malicious JAR cannot make this panic.

use std::io::Read;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const EOCD_MIN_LEN: usize = 22;
/// The end-of-central-directory comment is at most 0xFFFF bytes, so the record
/// starts no earlier than this many bytes before the end of the file.
const EOCD_SEARCH: usize = EOCD_MIN_LEN + u16::MAX as usize;

/// One central-directory entry: everything needed to read the member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JarEntry {
    /// The member name, `/`-separated and taken from the central directory.
    pub name: String,
    /// `0` stored, `8` deflated.
    pub method: u16,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    /// Offset of the entry's *local* header in the archive.
    pub header_offset: u64,
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| format!("jar: truncated u16 at offset {offset}"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("jar: truncated u32 at offset {offset}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// The central directory's offset and the number of entries it holds.
fn central_directory(bytes: &[u8]) -> Result<(usize, usize), String> {
    let start = bytes.len().saturating_sub(EOCD_SEARCH);
    let mut offset = bytes.len();
    while offset > start {
        offset -= 1;
        if u32_at(bytes, offset).ok() != Some(EOCD_SIGNATURE) {
            continue;
        }
        let comment_len = u16_at(bytes, offset + 20)? as usize;
        if offset + EOCD_MIN_LEN + comment_len != bytes.len() {
            continue;
        }
        let entries = u16_at(bytes, offset + 10)? as usize;
        let directory = u32_at(bytes, offset + 16)?;
        if entries == u16::MAX as usize || directory == u32::MAX {
            return Err("jar: ZIP64 archives are not supported".to_string());
        }
        return Ok((directory as usize, entries));
    }
    Err("jar: no end-of-central-directory record".to_string())
}

/// List every member name in the archive, in central-directory order.
pub fn member_names(bytes: &[u8]) -> Result<Vec<String>, String> {
    let (mut cursor, entries) = central_directory(bytes)?;
    let mut names = Vec::with_capacity(entries.min(4096));
    for _ in 0..entries {
        if u32_at(bytes, cursor)? != CENTRAL_SIGNATURE {
            return Err(format!("jar: bad central-directory record at {cursor}"));
        }
        let compressed_size = u32_at(bytes, cursor + 20)? as u64;
        let uncompressed_size = u32_at(bytes, cursor + 24)? as u64;
        let name_len = u16_at(bytes, cursor + 28)? as usize;
        let extra_len = u16_at(bytes, cursor + 30)? as usize;
        let comment_len = u16_at(bytes, cursor + 32)? as usize;
        if compressed_size == u32::MAX as u64 || uncompressed_size == u32::MAX as u64 {
            return Err("jar: ZIP64 entries are not supported".to_string());
        }
        let name_start = cursor + 46;
        let name_bytes = bytes
            .get(name_start..name_start + name_len)
            .ok_or_else(|| "jar: truncated member name".to_string())?;
        names.push(String::from_utf8_lossy(name_bytes).into_owned());
        cursor = name_start + name_len + extra_len + comment_len;
    }
    Ok(names)
}

/// Find `member` in the central directory.
///
/// A name the directory lists more than once is an **error**, not a
/// first-match win: see the module header. `Ok(None)` therefore means "no such
/// member", and `Err` means "the archive does not say which bytes answer".
pub fn find(bytes: &[u8], member: &str) -> Result<Option<JarEntry>, String> {
    let (mut cursor, entries) = central_directory(bytes)?;
    let mut matches: Vec<JarEntry> = Vec::new();
    for _ in 0..entries {
        if u32_at(bytes, cursor)? != CENTRAL_SIGNATURE {
            return Err(format!("jar: bad central-directory record at {cursor}"));
        }
        let flags = u16_at(bytes, cursor + 8)?;
        let method = u16_at(bytes, cursor + 10)?;
        let compressed_size = u32_at(bytes, cursor + 20)? as u64;
        let uncompressed_size = u32_at(bytes, cursor + 24)? as u64;
        let name_len = u16_at(bytes, cursor + 28)? as usize;
        let extra_len = u16_at(bytes, cursor + 30)? as usize;
        let comment_len = u16_at(bytes, cursor + 32)? as usize;
        let header_offset = u32_at(bytes, cursor + 42)? as u64;
        if compressed_size == u32::MAX as u64
            || uncompressed_size == u32::MAX as u64
            || header_offset == u32::MAX as u64
        {
            return Err("jar: ZIP64 entries are not supported".to_string());
        }
        let name_start = cursor + 46;
        let name_bytes = bytes
            .get(name_start..name_start + name_len)
            .ok_or_else(|| "jar: truncated member name".to_string())?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        if name == member {
            if flags & 0x0001 != 0 {
                return Err(format!("jar: member {member} is encrypted"));
            }
            if method != 0 && method != 8 {
                return Err(format!(
                    "jar: member {member} uses unsupported compression method {method}"
                ));
            }
            matches.push(JarEntry {
                name,
                method,
                compressed_size,
                uncompressed_size,
                header_offset,
            });
        }
        cursor = name_start + name_len + extra_len + comment_len;
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.pop().expect("exactly one entry"))),
        listed => Err(format!(
            "jar: member {member} is listed {listed} times in the central directory; \
             an archive that names a member twice does not say which bytes are the \
             verified ones"
        )),
    }
}

/// Read and inflate `member`, failing if the result would exceed `limit` bytes.
pub fn read_member(bytes: &[u8], member: &str, limit: usize) -> Result<Option<Vec<u8>>, String> {
    let Some(entry) = find(bytes, member)? else {
        return Ok(None);
    };
    if entry.uncompressed_size > limit as u64 {
        return Err(format!(
            "jar: member {member} declares {} bytes, over the {limit}-byte budget",
            entry.uncompressed_size
        ));
    }
    let header = entry.header_offset as usize;
    if u32_at(bytes, header)? != LOCAL_SIGNATURE {
        return Err(format!("jar: bad local header for {member}"));
    }
    let name_len = u16_at(bytes, header + 26)? as usize;
    let extra_len = u16_at(bytes, header + 28)? as usize;
    let data_start = header + 30 + name_len + extra_len;
    let compressed_end = data_start
        .checked_add(entry.compressed_size as usize)
        .ok_or_else(|| format!("jar: member {member} overflows the address space"))?;
    let compressed = bytes
        .get(data_start..compressed_end)
        .ok_or_else(|| format!("jar: truncated member data for {member}"))?;

    let mut out = Vec::with_capacity(entry.uncompressed_size.min(limit as u64) as usize);
    match entry.method {
        0 => out.extend_from_slice(compressed),
        _ => {
            let mut decoder = flate2::read::DeflateDecoder::new(compressed).take(limit as u64 + 1);
            decoder
                .read_to_end(&mut out)
                .map_err(|error| format!("jar: member {member} did not inflate: {error}"))?;
        }
    }
    if out.len() > limit {
        return Err(format!(
            "jar: member {member} inflated past the {limit}-byte budget"
        ));
    }
    if out.len() as u64 != entry.uncompressed_size {
        return Err(format!(
            "jar: member {member} inflated to {} bytes, not the declared {}",
            out.len(),
            entry.uncompressed_size
        ));
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    // The fixture that stands an archive up is shared with the integration
    // fixture, so the reader and its tests agree on exactly one ZIP writer.
    use arkts_lsp_test_support::jar::build_zip;

    /// A member whose *declared* size fits the budget but whose deflated stream
    /// inflates past it, by corrupting the central directory's size field.
    fn zip_declaring_less_than_it_inflates() -> Vec<u8> {
        let mut zip = build_zip(&[("a.json", 8, b"0123456789abcdefghij")]);
        let mut cursor = 0usize;
        while u32_at(&zip, cursor).ok() != Some(CENTRAL_SIGNATURE) {
            cursor += 1;
        }
        zip[cursor + 24..cursor + 28].copy_from_slice(&4u32.to_le_bytes());
        zip
    }

    #[test]
    fn a_stored_member_round_trips() {
        let zip = build_zip(&[("a/b.json", 0, b"{\"stored\":true}")]);
        assert_eq!(
            read_member(&zip, "a/b.json", 1024).expect("readable"),
            Some(b"{\"stored\":true}".to_vec())
        );
        assert_eq!(member_names(&zip).expect("names").as_slice(), ["a/b.json"]);
    }

    #[test]
    fn a_deflated_member_round_trips() {
        let payload = r#"{"$schema":"x","title":"a slightly longer document to compress"}"#;
        let zip = build_zip(&[("member.json", 8, payload.as_bytes())]);
        assert_eq!(
            read_member(&zip, "member.json", 4096).expect("readable"),
            Some(payload.as_bytes().to_vec())
        );
    }

    #[test]
    fn an_absent_member_is_not_an_error_but_a_search_is_impossible() {
        let zip = build_zip(&[("a/b.json", 0, b"{}")]);
        assert_eq!(read_member(&zip, "c/d.json", 1024).expect("readable"), None);
        assert!(find(&zip, "c/d.json").expect("directory").is_none());
    }

    #[test]
    fn a_member_over_the_budget_is_refused_with_its_size() {
        let zip = build_zip(&[("big.json", 0, &[b'x'; 64])]);
        let error = read_member(&zip, "big.json", 16).expect_err("refused");
        assert!(error.contains("declares 64 bytes"), "{error}");
    }

    #[test]
    fn a_declared_size_that_does_not_match_the_payload_is_refused() {
        let mut zip = build_zip(&[("a.json", 0, b"{}")]);
        // Corrupt the central directory's uncompressed size (first record).
        let mut cursor = 0usize;
        while u32_at(&zip, cursor).ok() != Some(CENTRAL_SIGNATURE) {
            cursor += 1;
        }
        zip[cursor + 24..cursor + 28].copy_from_slice(&9u32.to_le_bytes());
        let error = read_member(&zip, "a.json", 1024).expect_err("refused");
        assert!(error.contains("not the declared 9"), "{error}");
    }

    #[test]
    fn zip64_sentinels_are_refused() {
        let mut zip = build_zip(&[("a.json", 0, b"{}")]);
        let eocd = zip.len() - EOCD_MIN_LEN;
        zip[eocd + 10..eocd + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        let error = member_names(&zip).expect_err("refused");
        assert!(error.contains("ZIP64"), "{error}");
    }

    #[test]
    fn an_encrypted_member_is_refused() {
        let mut zip = build_zip(&[("a.json", 0, b"{}")]);
        let mut cursor = 0usize;
        while u32_at(&zip, cursor).ok() != Some(CENTRAL_SIGNATURE) {
            cursor += 1;
        }
        zip[cursor + 8..cursor + 10].copy_from_slice(&1u16.to_le_bytes());
        let error = read_member(&zip, "a.json", 1024).expect_err("refused");
        assert!(error.contains("encrypted"), "{error}");
    }

    #[test]
    fn an_unsupported_compression_method_is_refused() {
        let mut zip = build_zip(&[("a.json", 0, b"{}")]);
        let mut cursor = 0usize;
        while u32_at(&zip, cursor).ok() != Some(CENTRAL_SIGNATURE) {
            cursor += 1;
        }
        zip[cursor + 10..cursor + 12].copy_from_slice(&99u16.to_le_bytes());
        let error = read_member(&zip, "a.json", 1024).expect_err("refused");
        assert!(
            error.contains("unsupported compression method 99"),
            "{error}"
        );
    }

    #[test]
    fn a_buffer_without_an_eocd_is_refused_rather_than_scanned_forever() {
        let error = member_names(b"not a zip at all").expect_err("refused");
        assert!(error.contains("no end-of-central-directory"), "{error}");
    }

    /// The duplicate-member refusal: an archive that lists one name twice does
    /// not say which bytes are the verified ones, so the reader must not
    /// silently answer from the first of them.
    #[test]
    fn a_member_listed_twice_is_an_error_not_a_first_match() {
        let zip = build_zip(&[
            (
                "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json",
                0,
                b"one",
            ),
            (
                "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json",
                0,
                b"two",
            ),
        ]);
        let error = read_member(
            &zip,
            "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json",
            1024,
        )
        .expect_err("the duplicate must not resolve");
        assert!(
            error.contains("is listed 2 times"),
            "the reason must name the ambiguity: {error}"
        );
        assert!(
            find(
                &zip,
                "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json"
            )
            .is_err(),
            "the lookup itself refuses"
        );
        // A different name is still absent, not ambiguous.
        assert!(
            find(&zip, "other.json")
                .expect("the directory is readable")
                .is_none()
        );
    }

    /// A declared uncompressed size inside the budget, with a deflated stream
    /// that inflates past it: the `take(limit + 1)` guard has to catch the
    /// overrun instead of trusting what the archive claims about itself.
    #[test]
    fn an_inflation_past_the_budget_is_refused() {
        let zip = zip_declaring_less_than_it_inflates();
        let error = read_member(&zip, "a.json", 8).expect_err("refused");
        assert!(error.contains("inflated past the 8-byte budget"), "{error}");
    }
}
