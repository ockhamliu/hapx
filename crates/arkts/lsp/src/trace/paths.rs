//! Pure naming and time rules for the LSP protocol trace.
//!
//! Everything here is deterministic given its arguments, so the layout the
//! recorder writes (`<root>/<project folder>-<hash>/YYYYMMDD-HHmm-<id>.jsonl`)
//! can be pinned by tests without touching a filesystem or a clock. The one
//! exception is [`SessionId::generate`], which mixes in process entropy; its
//! pure half is [`SessionId::from_parts`].
//!
//! A session's file time is the **session start** captured once, when the
//! recorder session is created; it never follows the wall clock afterwards.
//! One random 128-bit identity is shared by every sink directory the session
//! writes to, so the session-common file and every project file have the same
//! name in their respective directories.
//!
//! Design: `docs/arkts-lsp-design.md` (debug-build protocol trace) and the
//! layout/compatibility notes in `docs/arkts-lsp.md` §"协议转储".

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// How many characters of the project name survive sanitising.
pub const PROJECT_NAME_CHARS: usize = 48;
/// Hex characters of the project path hash appended to the sanitised name.
pub const PROJECT_HASH_CHARS: usize = 16;
/// The directory that holds messages the broker cannot attribute to a project.
///
/// A project directory is always `<name>-<hash>`, so this name cannot collide
/// with one, and retention scans a project directory only.
pub const COMMON_DIRECTORY: &str = "_session-common";
/// The extension every trace file carries.
pub const TRACE_EXTENSION: &str = "jsonl";
/// Lowercase hex characters in the random half of a session identity: 128 bits
/// rendered without a leading `0x`, shared by every file of one session.
pub const SESSION_ID_HEX_CHARS: usize = 32;

/// `YYYYMMDD-HHmm`: the compact UTC label that prefixes a session file name.
const SESSION_LABEL_CHARS: usize = 13;
/// `YYYYMMDDTHHMMZ`: the legacy two-hour bucket label.
const LEGACY_BUCKET_LABEL_CHARS: usize = 14;

/// The identity of one traced project: the directory name to write under and
/// the canonical root it was derived from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectKey {
    /// `<sanitised folder name>-<hash of the canonical root>`, the single
    /// directory below the trace root that this project's files live in.
    pub directory: String,
    /// The canonical root the directory name was derived from.
    pub root: PathBuf,
}

impl ProjectKey {
    /// The key for the project rooted at `root`.
    ///
    /// The path is canonicalised when the filesystem allows it, so a symlinked
    /// spelling of the same project hashes to the same directory; when it does
    /// not (for example a root that no longer exists), the given path is used
    /// as-is and still isolates two different spellings from each other.
    pub fn of(root: &Path) -> ProjectKey {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let folder = canonical
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_owned());
        ProjectKey {
            directory: format!("{}-{}", sanitize_folder(&folder), short_hash(&canonical)),
            root: canonical,
        }
    }
}

/// A filesystem-safe project folder name: ASCII alphanumerics plus `-`, `_`
/// and `.` survive, everything else becomes `_`, the result is trimmed and
/// truncated, and an empty result becomes `project`.
///
/// The name is the human half of the project directory; the hash half is what
/// makes it unique, so losing information here is safe.
pub fn sanitize_folder(folder: &str) -> String {
    let mut sanitized = String::with_capacity(folder.len());
    for character in folder.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
    }
    let trimmed = sanitized.trim_matches(|character| matches!(character, '.' | '_' | '-'));
    let truncated: String = trimmed.chars().take(PROJECT_NAME_CHARS).collect();
    if truncated.is_empty() {
        "project".to_owned()
    } else {
        truncated
    }
}

/// The first [`PROJECT_HASH_CHARS`] hex characters of the SHA-256 of `path`.
fn short_hash(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path_bytes(path));
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(PROJECT_HASH_CHARS);
    for byte in digest.iter() {
        hex.push_str(&format!("{byte:02x}"));
        if hex.len() >= PROJECT_HASH_CHARS {
            break;
        }
    }
    hex.truncate(PROJECT_HASH_CHARS);
    hex
}

/// The bytes of `path` that identify it: the platform's own path bytes where
/// they are available, so two distinct paths can never collide through a lossy
/// string conversion.
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// One recorder session's trace identity: its UTC start instant and one random
/// 128-bit value.
///
/// The identity is captured once, when the session is created. The start
/// instant decides the `YYYYMMDD-HHmm` prefix of **every** file the session
/// writes (a sink whose first record arrives an hour later still uses it), and
/// the random value is the same `{id}` in the session-common directory and in
/// every project directory. There is deliberately no pid and no second
/// timestamp in the identity: two servers started in the same minute are told
/// apart by the random value alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionId {
    started_unix_millis: i64,
    id: String,
}

impl SessionId {
    /// The identity for a session that started at `started_unix_millis` (UTC)
    /// with `entropy` as its random value.
    pub fn from_parts(started_unix_millis: i64, entropy: u128) -> SessionId {
        SessionId {
            started_unix_millis,
            id: format!("{entropy:032x}"),
        }
    }

    /// The identity for a session created now, mixing the current time and the
    /// standard library's per-process randomness.
    pub fn generate() -> SessionId {
        SessionId::from_parts(now_unix_millis(), random_entropy())
    }

    /// A fresh identity with the same session start and a new random value.
    ///
    /// Only the file-open collision path uses this: a name that already exists
    /// must never receive a second session, so the recorder regenerates the
    /// random half while the session start (the file prefix) stays fixed.
    pub fn renewed(&self) -> SessionId {
        SessionId::from_parts(self.started_unix_millis, random_entropy())
    }

    /// The session start, in milliseconds since the Unix epoch (UTC).
    pub fn started_unix_millis(&self) -> i64 {
        self.started_unix_millis
    }

    /// The random identity as it appears in a file name: exactly
    /// [`SESSION_ID_HEX_CHARS`] lowercase hex characters.
    pub fn as_str(&self) -> &str {
        &self.id
    }

    /// The trace file name every sink of this session uses:
    /// `YYYYMMDD-HHmm-<id>.jsonl`, with the start minute in UTC.
    pub fn file_name(&self) -> String {
        session_file_name(self.started_unix_millis, &self.id)
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.id)
    }
}

/// The file name for a session that started at `started_unix_millis` with
/// random identity `id`: `YYYYMMDD-HHmm-<id>.jsonl`, where the label is the
/// start minute in **UTC**.
///
/// Pure so tests can pin a name without a clock or a filesystem; production
/// goes through [`SessionId::file_name`].
pub fn session_file_name(started_unix_millis: i64, id: &str) -> String {
    let seconds = started_unix_millis.div_euclid(1000);
    format!("{}-{id}.{TRACE_EXTENSION}", session_label(seconds),)
}

/// The random half of a [`SessionId`].
///
/// `RandomState` is seeded from the operating system, so hashing two of them
/// yields per-process randomness without adding a dependency to the workspace.
/// Two 64-bit draws make the full 128 bits; a session identity that collides is
/// still caught by the exclusive file creation and regenerated.
fn random_entropy() -> u128 {
    use std::hash::{BuildHasher as _, Hasher as _};

    fn draw(seed: u64) -> u64 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(seed);
        hasher.finish()
    }

    let high = draw(0x9e37_79b9_7f4a_7c15);
    let low = draw(high);
    (u128::from(high) << 64) | u128::from(low)
}

/// The current time as milliseconds since the Unix epoch.
///
/// A clock before the epoch is reported as `0` rather than as a negative
/// duration: a trace file labelled 1970 is a diagnosable oddity, while a
/// failed recorder is not.
pub fn now_unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// `YYYYMMDD-HHmm` for `unix_seconds` in UTC.
fn session_label(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let second_of_day = unix_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}",
        second_of_day / 3_600,
        (second_of_day % 3_600) / 60,
    )
}

/// The RFC 3339 UTC rendering of `unix_millis` with millisecond precision:
/// `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn timestamp_millis(unix_millis: i64) -> String {
    let seconds = unix_millis.div_euclid(1000);
    let millis = unix_millis.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        second_of_day / 3_600,
        (second_of_day % 3_600) / 60,
        second_of_day % 60,
    )
}

/// UTC civil date for `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = u32::try_from(day_of_year - (153 * month_prime + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    })
    .unwrap_or(1);
    (year + i64::from(month <= 2), month, day)
}

/// Days since 1970-01-01 for a UTC civil date (the inverse of
/// [`civil_from_days`]).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// A file name retention manages. New and legacy names share this shape so one
/// sort decides what is oldest regardless of which format produced it.
///
/// The derived order is the shared sort basis: the UTC time the name denotes,
/// then a deterministic tie-break (the session identity, then a legacy shard).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManagedFile {
    /// UTC start of the period the name denotes, in Unix seconds: the session
    /// start minute for the current format, the bucket start for a legacy name.
    pub time: i64,
    /// The session identity: the 32-hex id for the current format, the legacy
    /// `<UTC seconds>-<pid>-<entropy>` label for an old file.
    pub session: String,
    /// `0` for the current format (one file per session); the `.p<n>` number of
    /// a legacy shard.
    pub shard: u32,
}

/// Parse a file name the recorder manages, or `None` for anything else.
///
/// Both formats are recognised because retention must keep pruning what older
/// builds left behind:
///
/// * current: `YYYYMMDD-HHmm-<32 lowercase hex>.jsonl`
/// * legacy: `YYYYMMDDTHHMMZ-<legacy session>[.p<n>].jsonl`
///
/// Retention deletes only names this function accepts, and the same parse
/// decides the order in which files are pruned, so a stray file, a temporary
/// file or another tool's log is never touched.
pub fn managed_file(name: &str) -> Option<ManagedFile> {
    current_managed_file(name).or_else(|| legacy_managed_file(name))
}

/// Parse the current `YYYYMMDD-HHmm-<id>.jsonl` shape.
fn current_managed_file(name: &str) -> Option<ManagedFile> {
    let stem = name.strip_suffix(&format!(".{TRACE_EXTENSION}"))?;
    let label = stem.get(..SESSION_LABEL_CHARS)?;
    let identity = stem.get(SESSION_LABEL_CHARS + 1..)?;
    if identity.len() != SESSION_ID_HEX_CHARS
        || !identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let time = session_label_seconds(label)?;
    Some(ManagedFile {
        time,
        session: identity.to_owned(),
        shard: 0,
    })
}

/// Parse the legacy `<bucket>-<session>[.p<n>].jsonl` shape.
fn legacy_managed_file(name: &str) -> Option<ManagedFile> {
    let (bucket_text, rest) = name.split_at_checked(LEGACY_BUCKET_LABEL_CHARS)?;
    if !is_legacy_utc_label(bucket_text, 4) {
        return None;
    }
    let session_and_shard = rest.strip_prefix('-')?;
    let stem = session_and_shard.strip_suffix(&format!(".{TRACE_EXTENSION}"))?;
    let (session, shard) = match stem.rsplit_once(".p") {
        Some((session, shard)) => (session, shard.parse::<u32>().ok()?),
        None => (stem, 0),
    };
    // The legacy session identifier starts with its own UTC second label; what
    // follows (`-<pid>-<entropy>`) is opaque to retention, which only needs to
    // tell one recorder's files from another's.
    let session_label = session.get(..16)?;
    if !is_legacy_utc_label(session_label, 6)
        || session.as_bytes().get(session_label.len()) != Some(&b'-')
    {
        return None;
    }
    let time = legacy_label_seconds(bucket_text, 4)?;
    Some(ManagedFile {
        time,
        session: session.to_owned(),
        shard,
    })
}

/// The Unix seconds a `YYYYMMDD-HHmm` label denotes, when it is one.
fn session_label_seconds(text: &str) -> Option<i64> {
    if text.len() != SESSION_LABEL_CHARS
        || !text.is_ascii()
        || text.as_bytes().get(8) != Some(&b'-')
    {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = text.get(range)?;
        slice
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then_some(())?;
        slice.parse::<i64>().ok()
    };
    let year = digits(0..4)?;
    let month = u32::try_from(digits(4..6)?).ok()?;
    let day = u32::try_from(digits(6..8)?).ok()?;
    let hour = digits(9..11)?;
    let minute = digits(11..13)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60)
}

/// Whether `text` is a legacy `YYYYMMDDTHHMM[SS]Z` label with the given second
/// width.
fn is_legacy_utc_label(text: &str, second_digits: usize) -> bool {
    legacy_label_seconds(text, second_digits).is_some()
}

/// The Unix seconds a legacy `YYYYMMDDTHHMM[SS]Z` label denotes, when it is one.
fn legacy_label_seconds(text: &str, second_digits: usize) -> Option<i64> {
    let expected = LEGACY_BUCKET_LABEL_CHARS + if second_digits == 6 { 2 } else { 0 };
    if text.len() != expected || !text.is_ascii() {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes[8] != b'T' || bytes[expected - 1] != b'Z' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = text.get(range)?;
        slice
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then_some(())?;
        slice.parse::<i64>().ok()
    };
    let year = digits(0..4)?;
    let month = u32::try_from(digits(4..6)?).ok()?;
    let day = u32::try_from(digits(6..8)?).ok()?;
    let hour = digits(9..11)?;
    let minute = digits(11..13)?;
    let second = if second_digits == 6 {
        digits(13..15)?
    } else {
        0
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    if second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-07T22:00:00Z.
    const START_MILLIS: i64 = 1_791_410_400_000;
    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn session() -> SessionId {
        SessionId::from_parts(START_MILLIS, 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef)
    }

    #[test]
    fn a_session_file_name_is_the_utc_start_minute_and_the_shared_id() {
        assert_eq!(
            session().file_name(),
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl"
        );
        assert_eq!(session().as_str(), ID, "the line field is the file id");
        assert_eq!(
            session_file_name(1_791_410_400_999, ID),
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl",
            "the minute is fixed regardless of the seconds"
        );
        assert_eq!(
            session_file_name(0, ID),
            "19700101-0000-0123456789abcdef0123456789abcdef.jsonl"
        );
        // Before the epoch the civil conversion still lands on 1969-12-31.
        assert_eq!(
            session_file_name(-1, ID),
            "19691231-2359-0123456789abcdef0123456789abcdef.jsonl"
        );
    }

    #[test]
    fn the_file_label_is_utc_not_local() {
        // 2026-10-22T20:54:00Z is 2026-10-23 in UTC+14 and 2026-10-22 in
        // UTC-11; only the UTC date may appear in the name.
        let started = 1_792_702_440_000;
        assert_eq!(timestamp_millis(started), "2026-10-22T20:54:00.000Z");
        assert_eq!(
            session_file_name(started, ID),
            "20261022-2054-0123456789abcdef0123456789abcdef.jsonl"
        );
    }

    #[test]
    fn a_renewed_identity_keeps_the_start_and_changes_the_random_half() {
        let original = session();
        let renewed = original.renewed();
        assert_eq!(
            renewed.started_unix_millis(),
            original.started_unix_millis()
        );
        assert_ne!(renewed.as_str(), original.as_str());
        assert_eq!(
            renewed.file_name().get(..13),
            original.file_name().get(..13),
            "the start minute is unchanged"
        );
        assert_eq!(renewed.as_str().len(), SESSION_ID_HEX_CHARS);
    }

    #[test]
    fn generated_session_ids_differ_between_calls() {
        let first = SessionId::generate();
        let second = SessionId::generate();
        assert_ne!(first, second);
        assert_eq!(first.as_str().len(), SESSION_ID_HEX_CHARS);
        assert!(managed_file(&first.file_name()).is_some());
    }

    #[test]
    fn timestamp_renders_milliseconds_in_utc() {
        assert_eq!(timestamp_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            timestamp_millis(1_791_410_400_123),
            "2026-10-07T22:00:00.123Z"
        );
        assert_eq!(timestamp_millis(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(
            timestamp_millis(1_791_417_599_999),
            "2026-10-07T23:59:59.999Z"
        );
    }

    #[test]
    fn civil_conversion_round_trips_every_day_of_a_leap_year() {
        let start = days_from_civil(2024, 1, 1);
        for offset in 0..366 {
            let days = start + offset;
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days);
            assert_eq!(year, 2024);
        }
        // 1900 is not a leap year, 2000 is; the era rule handles both.
        assert_eq!(civil_from_days(days_from_civil(1900, 3, 1)), (1900, 3, 1));
        assert_eq!(civil_from_days(days_from_civil(2000, 2, 29)), (2000, 2, 29));
    }

    #[test]
    fn project_keys_are_sanitised_and_hash_isolated() {
        let key = ProjectKey::of(Path::new("/workspace/My App (v2)"));
        assert!(
            key.directory.starts_with("My_App__v2-"),
            "{}",
            key.directory
        );
        assert_eq!(
            key.directory.len(),
            "My_App__v2-".len() + PROJECT_HASH_CHARS
        );

        // Same folder name, different path: different directory.
        let other = ProjectKey::of(Path::new("/elsewhere/My App (v2)"));
        assert_ne!(key.directory, other.directory);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_spelling_of_one_project_shares_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("Real Name");
        std::fs::create_dir_all(&real).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            ProjectKey::of(&real).directory,
            ProjectKey::of(&link).directory
        );
    }

    #[test]
    fn project_key_falls_back_for_unnameable_and_empty_folders() {
        let root = ProjectKey::of(Path::new("/"));
        assert!(root.directory.starts_with("project-"), "{}", root.directory);
        assert_eq!(sanitize_folder("..."), "project");
        assert_eq!(sanitize_folder("收件箱"), "project");
    }

    #[test]
    fn sanitize_folder_truncates_and_keeps_ascii_only() {
        let long = "a".repeat(200);
        assert_eq!(sanitize_folder(&long).len(), PROJECT_NAME_CHARS);
        assert_eq!(sanitize_folder("app-1.2_x"), "app-1.2_x");
        assert!(
            sanitize_folder("收件箱")
                .chars()
                .all(|c| c == '_' || c.is_ascii_alphanumeric())
        );
    }

    #[test]
    fn managed_file_accepts_the_current_name_and_the_legacy_ones() {
        let current = managed_file(&session().file_name()).expect("a current name");
        assert_eq!(current.time, START_MILLIS.div_euclid(1000));
        assert_eq!(current.session, ID);
        assert_eq!(current.shard, 0);

        let legacy = "20261007T2200Z-20261007T220000Z-7-00000001.jsonl";
        let parsed = managed_file(legacy).expect("a legacy name");
        assert_eq!(parsed.time, 1_791_410_400);
        assert_eq!(parsed.shard, 0);
        assert_eq!(parsed.session, "20261007T220000Z-7-00000001");

        let sharded = managed_file("20261007T2200Z-20261007T220000Z-7-00000001.p12.jsonl")
            .expect("a legacy shard");
        assert_eq!(sharded.shard, 12);

        for rejected in [
            "",
            "lsp-trace.log",
            "20261007T2200Z.jsonl",
            "20261007T2200Z-20261007T220000Z-7-00000001.txt",
            "2026100XT2200Z-20261007T220000Z-7-00000001.jsonl",
            "20261307T2200Z-20261007T220000Z-7-00000001.jsonl",
            "20261007T2200Z-2026100XT220000Z-7-00000001.jsonl",
            "20261007T2200Z-20261007T220000Z-7-00000001.pX.jsonl",
            "20261007T2500Z-20261007T220000Z-7-00000001.jsonl",
            // Current shape, but one character short, uppercase hex, a second
            // time stamp, or a shard suffix is not a managed name.
            "20261007-2200-0123456789abcdef0123456789abcde.jsonl",
            "20261007-2200-0123456789ABCDEF0123456789ABCDEF.jsonl",
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl.p1",
            "20261007T220000Z-0123456789abcdef0123456789abcdef.jsonl",
            "2026100-2200-0123456789abcdef0123456789abcdef.jsonl",
            "20261307-2200-0123456789abcdef0123456789abcdef.jsonl",
            "20261007-2500-0123456789abcdef0123456789abcdef.jsonl",
            "20261007-2260-0123456789abcdef0123456789abcdef.jsonl",
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl.tmp",
        ] {
            assert!(managed_file(rejected).is_none(), "accepted {rejected}");
        }
    }

    #[test]
    fn managed_files_share_one_sort_basis_across_formats() {
        let mut names = vec![
            // current, same minute, different ids
            "20261007-2200-ffffffffffffffffffffffffffffffff.jsonl",
            "20261007-2200-00000000000000000000000000000000.jsonl",
            // legacy bucket and shard
            "20261007T2200Z-20261007T220000Z-7-00000001.jsonl",
            "20261007T2200Z-20261007T220000Z-7-00000001.p2.jsonl",
            "20261006T2000Z-20261006T200000Z-7-00000001.jsonl",
            // newer current file
            "20261008-0000-11111111111111111111111111111111.jsonl",
        ];
        names.sort_by_key(|name| managed_file(name));
        assert_eq!(
            names,
            vec![
                "20261006T2000Z-20261006T200000Z-7-00000001.jsonl",
                // At the same UTC second the tie-break is the session string:
                // an all-zero hex id sorts before the legacy label (which
                // starts with the year), and the shard orders the legacy pair.
                "20261007-2200-00000000000000000000000000000000.jsonl",
                "20261007T2200Z-20261007T220000Z-7-00000001.jsonl",
                "20261007T2200Z-20261007T220000Z-7-00000001.p2.jsonl",
                "20261007-2200-ffffffffffffffffffffffffffffffff.jsonl",
                "20261008-0000-11111111111111111111111111111111.jsonl",
            ]
        );
    }

    #[test]
    fn every_generated_name_round_trips_through_managed_file() {
        for seconds in [0, 1_791_410_400, -7_200, 4_102_444_740] {
            let session = SessionId::from_parts(seconds * 1000, 7);
            let name = session.file_name();
            let parsed = managed_file(&name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(parsed.time, seconds);
            assert_eq!(parsed.session, "00000000000000000000000000000007");
            assert_eq!(parsed.shard, 0);
        }
    }
}
