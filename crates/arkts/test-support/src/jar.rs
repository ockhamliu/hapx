//! Standing up a JAR in memory, for the tests that drive the schema adapter's
//! `JarMember` path.
//!
//! # Why this is not a general ZIP writer
//!
//! The adapter reads exactly one archive shape: a named member of a
//! version-stamped `ohos-resource-*.jar`. Its reader (`config_lang::schema::jar`)
//! deliberately understands only a small subset of the format and refuses
//! everything else, so the fixture that feeds it has to write that same subset
//! and nothing more: local headers, a central directory, and an EOCD. The CRC
//! fields are left zero because the reader never validates them — a JAR's CRC is
//! the archive tool's business, and the adapter verifies the *payload's*
//! SHA-256, which the tests recompute over the bytes they inserted.
//!
//! # Why it is shared rather than local
//!
//! Two callers need the same bytes: `analysis`/`config_lang`'s own unit tests
//! (which drive `load_registry_with_plan` straight through the member path) and
//! the integration fixture (`tests/support/configuration.rs`), which stands the archive up
//! under the plan's real path so the whole server path is exercised. A second
//! copy of a ZIP writer would be a second thing to keep in step with the
//! reader, which is the one file that defines what is supported.

use std::io::Write;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;

/// Build a small ZIP from `(member name, compression method, payload)` entries.
///
/// `method` is `0` (stored) or `8` (deflated); anything else is a fixture bug
/// and panics rather than writing an archive the reader would refuse for a
/// reason the test did not mean.
pub fn build_zip(entries: &[(&str, u16, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, method, payload) in entries {
        let compressed = match *method {
            0 => payload.to_vec(),
            8 => {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(payload).expect("deflates");
                encoder.finish().expect("finishes")
            }
            other => panic!("the fixture writes only methods 0 and 8, not {other}"),
        };
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        directory.extend_from_slice(&CENTRAL_SIGNATURE.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&method.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name_bytes);
    }
    let directory_offset = out.len() as u32;
    let directory_len = directory.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(&EOCD_SIGNATURE.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&directory_len.to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
