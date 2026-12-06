// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! A minimal, dependency-free ZIP writer for the performance report.
//!
//! The report is one ZIP because the issue asks for a single file a user can
//! share, and the entries are small text documents. Compression is deliberately
//! **stored** (method 0): adding a deflate dependency to the product binary to
//! shrink a few hundred kilobytes of JSON/CSV would trade release size and
//! supply-chain surface for a rounding error in the download, and stored entries
//! keep the container trivially inspectable with `unzip -p`.
//!
//! The writer emits the classic (non-ZIP64) format: a 4 GiB archive cap and
//! 65,535 entries are exactly the format's limits, so both are checked and
//! reported rather than silently truncated. Entries are written in call order
//! with no data descriptors, because every entry's size and CRC are known before
//! its bytes are written.
//!
//! # What is tested
//!
//! [`tests`] reads the produced bytes back with an independent parser (local
//! headers + central directory + end-of-central-directory), checks the CRC-32
//! against the reference polynomial, and asserts that a second entry's data does
//! not shift the first's offset — a defect that a "does `unzip` accept it?" check
//! alone would not catch.

use std::io::Write;

/// The local file header signature.
const LOCAL_HEADER: u32 = 0x0403_4b50;
/// The central directory header signature.
const CENTRAL_HEADER: u32 = 0x0201_4b50;
/// The end-of-central-directory signature.
const END_OF_DIRECTORY: u32 = 0x0605_4b50;
/// ZIP stores MS-DOS date/time fields; 1980-01-01 is the format's minimum.
const DOS_EPOCH_YEAR: i64 = 1980;

/// The ZIP format's own limits, checked before anything is written.
const MAX_ENTRIES: usize = 65_535;
const MAX_SIZE: u64 = 0xffff_ffff;

/// One written entry, kept for the central directory.
struct Entry {
    name: String,
    crc32: u32,
    size: u32,
    offset: u32,
    dos_time: u16,
    dos_date: u16,
}

/// The MS-DOS date/time pair for one civil reading.
///
/// The conversion clamps to the format's range (1980..=2107) instead of
/// wrapping: a clock outside that window is not a reason to fail a report, and
/// a clamped, visibly odd timestamp is better than a negative one.
fn dos_datetime(civil: &crate::perf::time::Civil) -> (u16, u16) {
    let year = civil.year.clamp(DOS_EPOCH_YEAR, DOS_EPOCH_YEAR + 127);
    let dos_date = (((year - DOS_EPOCH_YEAR) as u16) << 9)
        | (u16::try_from(civil.month).unwrap_or(1) << 5)
        | u16::try_from(civil.day).unwrap_or(1);
    let dos_time = (u16::try_from(civil.hour).unwrap_or(0) << 11)
        | (u16::try_from(civil.minute).unwrap_or(0) << 5)
        | (u16::try_from(civil.second).unwrap_or(0) / 2);
    (dos_time, dos_date)
}

/// The CRC-32 table, computed at compile time.
const CRC_TABLE: [u32; 256] = build_crc_table();

const fn build_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                0xedb8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

/// The CRC-32 (IEEE 802.3) of `bytes`, the value a ZIP entry stores.
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc = CRC_TABLE[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// A ZIP archive written straight into `sink`.
pub(crate) struct Writer<W: Write> {
    sink: W,
    entries: Vec<Entry>,
    offset: u64,
}

impl<W: Write> Writer<W> {
    pub(crate) fn new(sink: W) -> Self {
        Self {
            sink,
            entries: Vec::new(),
            offset: 0,
        }
    }

    /// Append one stored entry.
    ///
    /// The size and entry-count limits are the format's, and an entry that
    /// cannot be represented is refused before a partial header is written.
    pub(crate) fn entry(
        &mut self,
        name: &str,
        data: &[u8],
        modified: &crate::perf::time::Civil,
    ) -> Result<(), String> {
        if self.entries.len() >= MAX_ENTRIES {
            return Err(format!(
                "a ZIP without ZIP64 holds at most {MAX_ENTRIES} entries"
            ));
        }
        if data.len() as u64 > MAX_SIZE {
            return Err(format!("entry {name} is larger than 4 GiB"));
        }
        let name_bytes = name.as_bytes();
        let name_length = u16::try_from(name_bytes.len())
            .map_err(|_| format!("entry name {name} is too long"))?;
        let size = u32::try_from(data.len()).map_err(|_| format!("entry {name} is too large"))?;
        let offset =
            u32::try_from(self.offset).map_err(|_| "the archive passed 4 GiB".to_owned())?;
        let crc32 = crc32(data);
        let (dos_time, dos_date) = dos_datetime(modified);

        let mut header = Vec::with_capacity(30 + name_bytes.len());
        header.extend_from_slice(&LOCAL_HEADER.to_le_bytes());
        header.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        header.extend_from_slice(&0u16.to_le_bytes()); // flags: none
        header.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        header.extend_from_slice(&dos_time.to_le_bytes());
        header.extend_from_slice(&dos_date.to_le_bytes());
        header.extend_from_slice(&crc32.to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&name_length.to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        header.extend_from_slice(name_bytes);
        self.write(&header)?;
        self.write(data)?;
        self.entries.push(Entry {
            name: name.to_owned(),
            crc32,
            size,
            offset,
            dos_time,
            dos_date,
        });
        Ok(())
    }

    /// Write the central directory and the end-of-central-directory record.
    pub(crate) fn finish(mut self) -> Result<W, String> {
        let directory_offset =
            u32::try_from(self.offset).map_err(|_| "the archive passed 4 GiB".to_owned())?;
        let mut directory = Vec::new();
        for entry in &self.entries {
            directory.extend_from_slice(&CENTRAL_HEADER.to_le_bytes());
            directory.extend_from_slice(&20u16.to_le_bytes()); // version made by: 2.0
            directory.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
            directory.extend_from_slice(&0u16.to_le_bytes()); // flags
            directory.extend_from_slice(&0u16.to_le_bytes()); // method: stored
            directory.extend_from_slice(&entry.dos_time.to_le_bytes());
            directory.extend_from_slice(&entry.dos_date.to_le_bytes());
            directory.extend_from_slice(&entry.crc32.to_le_bytes());
            directory.extend_from_slice(&entry.size.to_le_bytes());
            directory.extend_from_slice(&entry.size.to_le_bytes());
            let name_length = u16::try_from(entry.name.len())
                .map_err(|_| "an entry name is too long".to_owned())?;
            directory.extend_from_slice(&name_length.to_le_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes()); // extra
            directory.extend_from_slice(&0u16.to_le_bytes()); // comment
            directory.extend_from_slice(&0u16.to_le_bytes()); // disk number
            directory.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
            directory.extend_from_slice(&0u32.to_le_bytes()); // external attributes
            directory.extend_from_slice(&entry.offset.to_le_bytes());
            directory.extend_from_slice(entry.name.as_bytes());
        }
        let directory_size = u32::try_from(directory.len())
            .map_err(|_| "the central directory is larger than 4 GiB".to_owned())?;
        let count = u16::try_from(self.entries.len())
            .map_err(|_| "too many entries for a ZIP without ZIP64".to_owned())?;
        self.write(&directory)?;
        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&END_OF_DIRECTORY.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes()); // this disk
        end.extend_from_slice(&0u16.to_le_bytes()); // disk with the directory
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&count.to_le_bytes());
        end.extend_from_slice(&directory_size.to_le_bytes());
        end.extend_from_slice(&directory_offset.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes()); // archive comment length
        self.write(&end)?;
        Ok(self.sink)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.sink
            .write_all(bytes)
            .map_err(|error| format!("writing the report archive failed: {error}"))?;
        self.offset = self
            .offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| "the archive offset overflowed".to_owned())?;
        Ok(())
    }
}

/// Read an archive back with an independent parser: `(name, data, crc)` per
/// entry, in central-directory order.
///
/// Test-only: production never reads the archive it just wrote, and a reader in
/// the product would be a second parser to keep correct for no user.
#[cfg(test)]
pub(crate) fn read_entries(archive: &[u8]) -> Vec<(String, Vec<u8>, u32)> {
    let end = archive.len() - 22;
    assert_eq!(
        u32::from_le_bytes([
            archive[end],
            archive[end + 1],
            archive[end + 2],
            archive[end + 3]
        ]),
        END_OF_DIRECTORY
    );
    let count = usize::from(u16::from_le_bytes([archive[end + 10], archive[end + 11]]));
    let directory = u32::from_le_bytes([
        archive[end + 16],
        archive[end + 17],
        archive[end + 18],
        archive[end + 19],
    ]) as usize;
    let mut found = Vec::with_capacity(count);
    // Entries are variable length (46-byte header plus the name), so the next
    // record is found by advancing over this one, not by a fixed stride.
    let mut header = directory;
    for _ in 0..count {
        let field = |at: usize| {
            u32::from_le_bytes([
                archive[header + at],
                archive[header + at + 1],
                archive[header + at + 2],
                archive[header + at + 3],
            ])
        };
        assert_eq!(field(0), CENTRAL_HEADER);
        let crc = field(16);
        let size = field(20) as usize;
        let name_length = usize::from(u16::from_le_bytes([
            archive[header + 28],
            archive[header + 29],
        ]));
        let offset = field(42) as usize;
        let name =
            String::from_utf8_lossy(&archive[header + 46..header + 46 + name_length]).into_owned();
        assert_eq!(
            u32::from_le_bytes([
                archive[offset],
                archive[offset + 1],
                archive[offset + 2],
                archive[offset + 3]
            ]),
            LOCAL_HEADER
        );
        let local_name_length = usize::from(u16::from_le_bytes([
            archive[offset + 26],
            archive[offset + 27],
        ]));
        let local_extra = usize::from(u16::from_le_bytes([
            archive[offset + 28],
            archive[offset + 29],
        ]));
        let start = offset + 30 + local_name_length + local_extra;
        let data = archive[start..start + size].to_vec();
        assert_eq!(crc32(&data), crc, "the CRC of {name} matches its data");
        found.push((name, data, crc));
        header += 46 + name_length;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perf::time::Civil;

    const MODIFIED: Civil = Civil {
        year: 2026,
        month: 10,
        day: 28,
        hour: 7,
        minute: 30,
        second: 12,
    };

    #[test]
    fn the_reference_crc_values_are_matched() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b"a"), 0xe8b7_be43);
    }

    #[test]
    fn two_entries_round_trip_with_their_offsets_intact() {
        let mut writer = Writer::new(Vec::new());
        writer
            .entry("manifest.json", b"{\"schema\":\"hapx-perf/2\"}", &MODIFIED)
            .unwrap();
        writer.entry("README.md", b"read me", &MODIFIED).unwrap();
        let archive = writer.finish().unwrap();
        let entries = read_entries(&archive);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "manifest.json");
        assert_eq!(entries[0].1, b"{\"schema\":\"hapx-perf/2\"}");
        assert_eq!(entries[1].0, "README.md");
        assert_eq!(entries[1].1, b"read me");
    }

    #[test]
    fn an_archive_with_no_entries_is_still_a_valid_zip() {
        let archive = Writer::new(Vec::new()).finish().unwrap();
        assert_eq!(archive.len(), 22);
        assert!(read_entries(&archive).is_empty());
    }

    #[test]
    fn the_dos_date_is_clamped_to_the_format_range() {
        let early = Civil {
            year: 1969,
            month: 12,
            day: 31,
            hour: 23,
            minute: 59,
            second: 59,
        };
        let (time, date) = dos_datetime(&early);
        assert_eq!(date >> 9, 0, "1980 is the format's zero year");
        assert_eq!(time, (23 << 11) | (59 << 5) | (59 / 2));
        let late = Civil {
            year: 3000,
            ..MODIFIED
        };
        let (_, date) = dos_datetime(&late);
        assert_eq!(date >> 9, 127, "2107 is the format's maximum year");
    }

    #[test]
    fn a_name_too_long_for_the_format_is_refused() {
        let mut writer = Writer::new(Vec::new());
        let name = "x".repeat(usize::from(u16::MAX) + 1);
        assert!(writer.entry(&name, b"", &MODIFIED).is_err());
    }
}
