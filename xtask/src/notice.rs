use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use encoding_rs::Encoding;
use flate2::read::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;
use url::{Host, Url};

use crate::{TARGETS, run};

const NOTICE_MANIFEST: &str = "xtask/notice.toml";
const NOTICE_SCHEMA_VERSION: u32 = 1;
const NOTICE_CACHE_ENV: &str = "HAPX_NOTICE_CACHE_DIR";
const DEFAULT_NOTICE_CACHE: &str = "target/notice-cache";
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    sources: Vec<Source>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    id: String,
    license: String,
    locator: Locator,
    documents: Vec<Document>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Locator {
    Git {
        repository: String,
        revision: String,
    },
    Package {
        name: String,
        version: String,
        url: String,
        sha256: String,
        archive_format: String,
    },
    Standard {
        url: String,
        version: String,
        sha256: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Document {
    LicenseFile {
        path: String,
        sha256: String,
    },
    NoticeFile {
        path: String,
        sha256: String,
    },
    HtmlSection {
        url: String,
        sha256: String,
        extracted_sha256: String,
        heading: String,
        end_marker: String,
        charset: String,
        line_width: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitProvider {
    GitHub,
    GitCode,
}

#[derive(Debug)]
enum FetchedDocument {
    License { text: String },
    Notice { label: String, text: String },
}

#[derive(Debug, Clone, Copy)]
enum FileDocumentKind {
    License,
    Notice,
}

#[derive(Debug, Default)]
struct NoticeSections {
    licenses: Vec<LicenseSection>,
    notices: Vec<NoticeSection>,
}

#[derive(Debug)]
struct LicenseSection {
    label: String,
    applies_to: Vec<String>,
    text: String,
}

#[derive(Debug, Clone)]
struct NoticeSection {
    identity: String,
    document: String,
    text: String,
}

impl NoticeSections {
    fn add_license(&mut self, label: &str, identity: &str, text: String) {
        if let Some(section) = self
            .licenses
            .iter_mut()
            .find(|section| section.label.as_str() == label && section.text == text)
        {
            if !section
                .applies_to
                .iter()
                .any(|existing| existing == identity)
            {
                section.applies_to.push(identity.to_owned());
            }
        } else {
            self.licenses.push(LicenseSection {
                label: label.to_owned(),
                applies_to: vec![identity.to_owned()],
                text,
            });
        }
    }

    fn add_notice(&mut self, identity: &str, document: &str, text: String) {
        self.notices.push(NoticeSection {
            identity: identity.to_owned(),
            document: document.to_owned(),
            text,
        });
    }
}

trait Fetcher {
    fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>>;
}

struct HttpFetcher {
    agent: ureq::Agent,
}

impl HttpFetcher {
    fn new() -> Self {
        Self::with_timeouts(CONNECT_TIMEOUT, READ_TIMEOUT, WRITE_TIMEOUT)
    }

    fn with_timeouts(connect: Duration, read: Duration, write: Duration) -> Self {
        let agent = Self::agent_builder(connect, read, write).build();
        Self { agent }
    }

    fn agent_builder(connect: Duration, read: Duration, write: Duration) -> ureq::AgentBuilder {
        ureq::AgentBuilder::new()
            .https_only(true)
            .user_agent(concat!("hapx-notice/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(connect)
            .timeout_read(read)
            .timeout_write(write)
    }

    #[cfg(test)]
    fn insecure_local_with_timeouts(connect: Duration, read: Duration, write: Duration) -> Self {
        let agent = ureq::AgentBuilder::new()
            .user_agent(concat!("hapx-notice/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(connect)
            .timeout_read(read)
            .timeout_write(write)
            .build();
        Self { agent }
    }

    #[cfg(test)]
    fn with_tls_config(
        connect: Duration,
        read: Duration,
        write: Duration,
        tls_config: std::sync::Arc<rustls::ClientConfig>,
    ) -> Self {
        let agent = Self::agent_builder(connect, read, write)
            .tls_config(tls_config)
            .build();
        Self { agent }
    }
}

impl Fetcher for HttpFetcher {
    fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
        let response = self.agent.get(url).call().map_err(|error| match error {
            ureq::Error::Status(status, _) => anyhow::anyhow!("HTTP status {status} for {url}"),
            ureq::Error::Transport(error) => anyhow::anyhow!("network error for {url}: {error}"),
        })?;
        ensure!(
            (200..300).contains(&response.status()),
            "HTTP status {} for {url}",
            response.status()
        );
        if let Some(length) = response
            .header("content-length")
            .and_then(|value| value.parse::<usize>().ok())
        {
            ensure!(
                length <= max_bytes,
                "response from {url} is {length} bytes, exceeding the {max_bytes}-byte limit"
            );
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut body)
            .with_context(|| format!("read response body from {url}"))?;
        ensure!(
            body.len() <= max_bytes,
            "response from {url} exceeds the {max_bytes}-byte limit"
        );
        Ok(body)
    }
}

struct Cache {
    directory: PathBuf,
}

impl Cache {
    fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    fn from_env() -> Self {
        let directory = env::var_os(NOTICE_CACHE_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_NOTICE_CACHE));
        Self::new(directory)
    }

    fn path(&self, url: &str, expected: &str) -> PathBuf {
        self.directory.join(format!(
            "{}.bin",
            sha256_hex(format!("{url}\n{expected}").as_bytes())
        ))
    }

    fn load(&self, url: &str, expected: &str, max_bytes: usize) -> Result<Option<Vec<u8>>> {
        let path = self.path(url, expected);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect notice cache {}", path.display()));
            }
        };
        ensure!(
            metadata.is_file(),
            "notice cache entry {} is not a regular file",
            path.display()
        );
        ensure!(
            metadata.len() <= max_bytes as u64,
            "notice cache entry for {url} exceeds the {max_bytes}-byte limit"
        );
        let bytes = fs::read(&path)
            .with_context(|| format!("read notice cache entry {}", path.display()))?;
        ensure!(!bytes.is_empty(), "notice cache entry for {url} is empty");
        let actual = sha256_hex(&bytes);
        ensure!(
            actual == expected,
            "notice cache checksum mismatch for {url}: expected SHA-256 {expected}, got {actual}"
        );
        Ok(Some(bytes))
    }

    fn store(&self, url: &str, expected: &str, bytes: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.directory).with_context(|| {
            format!("create notice cache directory {}", self.directory.display())
        })?;
        let path = self.path(url, expected);
        let mut temporary = tempfile::NamedTempFile::new_in(&self.directory)
            .context("create temporary notice cache entry")?;
        temporary
            .write_all(bytes)
            .context("write temporary notice cache entry")?;
        temporary
            .as_file_mut()
            .sync_all()
            .context("sync temporary notice cache entry")?;
        temporary
            .persist(&path)
            .with_context(|| format!("persist notice cache entry {}", path.display()))?;
        Ok(())
    }
}

struct Downloader<'a> {
    fetcher: &'a dyn Fetcher,
    cache: &'a Cache,
}

impl<'a> Downloader<'a> {
    fn new(fetcher: &'a dyn Fetcher, cache: &'a Cache) -> Self {
        Self { fetcher, cache }
    }

    fn fetch_verified(&self, url: &str, expected: &str, max_bytes: usize) -> Result<Vec<u8>> {
        if let Some(bytes) = self.cache.load(url, expected, max_bytes)? {
            return Ok(bytes);
        }
        let bytes = self
            .fetcher
            .get(url, max_bytes)
            .with_context(|| format!("download {url}"))?;
        ensure!(!bytes.is_empty(), "downloaded document {url} is empty");
        ensure!(
            bytes.len() <= max_bytes,
            "downloaded document {url} exceeds the {max_bytes}-byte limit"
        );
        let actual = sha256_hex(&bytes);
        ensure!(
            actual == expected,
            "checksum mismatch for {url}: expected SHA-256 {expected}, got {actual}"
        );
        self.cache.store(url, expected, &bytes)?;
        Ok(bytes)
    }
}

fn read_manifest(path: &Path) -> Result<Manifest> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read notice manifest {}", path.display()))?;
    parse_manifest(&text).with_context(|| format!("process notice manifest {}", path.display()))
}

fn parse_manifest(text: &str) -> Result<Manifest> {
    let manifest: Manifest =
        toml::from_str(text).context("parse notice manifest as TOML for schema version 1")?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &Manifest) -> Result<()> {
    ensure!(
        manifest.schema == NOTICE_SCHEMA_VERSION,
        "unsupported notice manifest schema version {} (expected {NOTICE_SCHEMA_VERSION})",
        manifest.schema
    );
    ensure!(
        !manifest.sources.is_empty(),
        "notice manifest must declare at least one source"
    );

    let mut source_ids = BTreeSet::new();
    for source in &manifest.sources {
        let id = &source.id;
        validate_id("source", id)?;
        ensure!(
            !source_ids.contains(id.as_str()),
            "duplicate source id {id:?}"
        );
        source_ids.insert(id.as_str());
        validate_nonempty(
            &format!("source {id:?} license identifier"),
            &source.license,
        )?;
        validate_locator(id, &source.locator)?;

        ensure!(
            !source.documents.is_empty(),
            "source {id:?} must declare at least one upstream document"
        );
        for (index, document) in source.documents.iter().enumerate() {
            validate_document(id, index, document)?;
            match (&source.locator, document) {
                (Locator::Git { .. } | Locator::Package { .. }, Document::LicenseFile { .. })
                | (Locator::Git { .. } | Locator::Package { .. }, Document::NoticeFile { .. }) => {}
                (Locator::Standard { .. }, Document::HtmlSection { .. }) => {}
                _ => bail!(
                    "source {id:?} document {} has a kind not supported by its locator",
                    index + 1
                ),
            }
        }
    }
    Ok(())
}

fn validate_document(source: &str, index: usize, document: &Document) -> Result<()> {
    let prefix = format!("source {source:?} document {}", index + 1);
    match document {
        Document::LicenseFile { path, sha256 } | Document::NoticeFile { path, sha256 } => {
            validate_repo_relative_path(&format!("{prefix} path"), path)?;
            validate_hex_digest(&format!("{prefix} SHA-256"), sha256, 64)?;
        }
        Document::HtmlSection {
            url,
            sha256,
            extracted_sha256,
            heading,
            end_marker,
            charset,
            line_width,
        } => {
            parse_https_url(&format!("{prefix} URL"), url)?;
            validate_hex_digest(&format!("{prefix} SHA-256"), sha256, 64)?;
            validate_hex_digest(&format!("{prefix} extracted SHA-256"), extracted_sha256, 64)?;
            validate_nonempty(&format!("{prefix} heading selector"), heading)?;
            validate_nonempty(&format!("{prefix} end-marker selector"), end_marker)?;
            ensure!(
                Encoding::for_label(charset.as_bytes()).is_some(),
                "{prefix} has unsupported character encoding {charset:?}"
            );
            ensure!(
                (20..=200).contains(line_width),
                "{prefix} line_width must be between 20 and 200"
            );
        }
    }
    Ok(())
}

fn validate_locator(source: &str, locator: &Locator) -> Result<()> {
    let prefix = format!("source {source:?} locator");
    match locator {
        Locator::Git {
            repository,
            revision,
        } => {
            git_repository_parts(repository)
                .with_context(|| format!("{prefix} repository {repository:?}"))?;
            validate_hex_digest(&format!("{prefix} revision"), revision, 40)?;
        }
        Locator::Package {
            name,
            version,
            url,
            sha256,
            archive_format,
        } => {
            validate_nonempty(&format!("{prefix} package name"), name)?;
            validate_nonempty(&format!("{prefix} package version"), version)?;
            ensure!(
                !name.chars().any(char::is_whitespace) && !version.chars().any(char::is_whitespace),
                "{prefix} package name and version must not contain whitespace"
            );
            parse_https_url(&format!("{prefix} package archive URL"), url)?;
            validate_hex_digest(&format!("{prefix} package archive SHA-256"), sha256, 64)?;
            ensure!(
                archive_format == "tar.gz",
                "{prefix} has unsupported package archive format {archive_format:?}; only \"tar.gz\" is supported"
            );
        }
        Locator::Standard {
            url,
            version,
            sha256,
        } => {
            parse_https_url(&format!("{prefix} schema URL"), url)?;
            validate_nonempty(&format!("{prefix} standard version"), version)?;
            validate_hex_digest(&format!("{prefix} schema SHA-256"), sha256, 64)?;
        }
    }
    Ok(())
}

fn validate_nonempty(label: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{label} must not be empty");
    Ok(())
}

fn validate_id(kind: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && value
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
        "{kind} id {value:?} must use lowercase ASCII letters, digits, and hyphens"
    );
    Ok(())
}

fn validate_hex_digest(label: &str, value: &str, length: usize) -> Result<()> {
    ensure!(
        value.len() == length
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "{label} must be exactly {length} lowercase hexadecimal characters"
    );
    Ok(())
}

fn parse_https_url(label: &str, value: &str) -> Result<Url> {
    ensure!(
        !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control()),
        "{label} must not contain whitespace or control characters, got {value:?}"
    );
    let parsed = Url::parse(value).map_err(|error| {
        anyhow::anyhow!("{label} must be a valid HTTPS URL, got {value:?}: {error}")
    })?;
    ensure!(
        parsed.scheme() == "https",
        "{label} must be an HTTPS URL, got {value:?}"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "{label} must not contain credentials, got {value:?}"
    );
    match parsed.host() {
        Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => {}
        Some(Host::Domain(domain)) if valid_domain(domain) => {}
        _ => bail!(
            "{label} must be a valid HTTPS URL with a valid host name or IP address, got {value:?}"
        ),
    }
    Ok(parsed)
}

fn valid_domain(domain: &str) -> bool {
    if domain.is_empty()
        || domain.len() > 253
        || !domain.contains('.')
        || domain
            .split('.')
            .all(|label| !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn validate_repo_relative_path(label: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{label} must not be empty");
    ensure!(
        !value.starts_with('/')
            && !value.ends_with('/')
            && !value.contains('\\')
            && !value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
            && value.chars().all(|ch| {
                ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | '@' | '+')
            }),
        "{label} {value:?} must be a normalized repository-relative path using `/` separators"
    );
    ensure!(
        !value
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == ".."),
        "{label} {value:?} must be a normalized repository-relative path without `.` or `..`"
    );
    Ok(())
}

fn git_repository_parts(repository: &str) -> Result<(String, String, GitProvider)> {
    let parsed = parse_https_url("repository", repository)?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let provider = match host.as_str() {
        "github.com" => GitProvider::GitHub,
        "gitcode.com" => GitProvider::GitCode,
        _ => {
            bail!(
                "unsupported git repository host {host:?} in {repository:?}; supported hosts: github.com, gitcode.com"
            )
        }
    };
    ensure!(
        parsed.query().is_none() && parsed.fragment().is_none(),
        "git repository URL {repository:?} must not contain a query or fragment"
    );
    let segments: Vec<_> = parsed
        .path_segments()
        .with_context(|| format!("git repository URL {repository:?} has no path"))?
        .filter(|segment| !segment.is_empty())
        .collect();
    ensure!(
        segments.len() == 2,
        "git repository URL {repository:?} must name an owner and repository"
    );
    let owner = segments[0].to_owned();
    let repository_name = segments[1].strip_suffix(".git").unwrap_or(segments[1]);
    ensure!(
        !owner.is_empty() && !repository_name.is_empty(),
        "git repository URL {repository:?} must name an owner and repository"
    );
    Ok((owner, repository_name.to_owned(), provider))
}

fn git_raw_url(repository: &str, revision: &str, path: &str) -> Result<String> {
    let (owner, repository_name, provider) = git_repository_parts(repository)?;
    Ok(match provider {
        GitProvider::GitHub => {
            format!("https://raw.githubusercontent.com/{owner}/{repository_name}/{revision}/{path}")
        }
        GitProvider::GitCode => {
            format!("https://raw.gitcode.com/{owner}/{repository_name}/raw/{revision}/{path}")
        }
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn verify_checksum(label: &str, bytes: &[u8], expected: &str) -> Result<()> {
    let actual = sha256_hex(bytes);
    ensure!(
        actual == expected,
        "{label} checksum mismatch: expected SHA-256 {expected}, got {actual}"
    );
    Ok(())
}

fn source_identity(source: &Source) -> Result<String> {
    match &source.locator {
        Locator::Git {
            repository,
            revision,
        } => {
            let (owner, repository_name, _) = git_repository_parts(repository)
                .with_context(|| format!("derive repository identity for {repository:?}"))?;
            Ok(format!(
                "{owner}/{repository_name} — {repository} — {revision}"
            ))
        }
        Locator::Package {
            name, version, url, ..
        } => Ok(format!("{name} — {url} — {version}")),
        Locator::Standard { url, version, .. } => Ok(format!("{} — {url} — {version}", source.id)),
    }
}

fn collect_notice_sections(
    manifest: &Manifest,
    downloader: &Downloader<'_>,
) -> Result<NoticeSections> {
    let mut sections = NoticeSections::default();
    for source in &manifest.sources {
        let identity = source_identity(source)
            .with_context(|| format!("derive identity for source {:?}", source.id))?;
        let documents = fetch_documents(source, downloader)
            .with_context(|| format!("render source {:?}", source.id))?;
        for document in documents {
            match document {
                FetchedDocument::License { text } => {
                    sections.add_license(source.license.trim(), &identity, text);
                }
                FetchedDocument::Notice { label, text } => {
                    sections.add_notice(&identity, &label, text);
                }
            }
        }
    }
    Ok(sections)
}

fn write_license_section(notice: &mut String, section: &LicenseSection) -> Result<()> {
    writeln!(notice, "\n{}", section.label)?;
    writeln!(notice, "Applies to:")?;
    for identity in &section.applies_to {
        writeln!(notice, "- {identity}")?;
    }
    writeln!(notice, "\n{}", section.text.trim_end())?;
    Ok(())
}

fn write_notice_sections(notice: &mut String, sections: &[NoticeSection]) -> Result<()> {
    if sections.is_empty() {
        return Ok(());
    }
    writeln!(notice, "\nDependency notices")?;
    for section in sections {
        writeln!(
            notice,
            "\n{} — {}\n\n{}",
            section.identity,
            section.document,
            section.text.trim_end()
        )?;
    }
    Ok(())
}

fn file_document(document: &Document) -> Option<(&str, &str, FileDocumentKind)> {
    match document {
        Document::LicenseFile { path, sha256 } => Some((path, sha256, FileDocumentKind::License)),
        Document::NoticeFile { path, sha256 } => Some((path, sha256, FileDocumentKind::Notice)),
        Document::HtmlSection { .. } => None,
    }
}

fn fetch_documents(source: &Source, downloader: &Downloader<'_>) -> Result<Vec<FetchedDocument>> {
    match &source.locator {
        Locator::Git {
            repository,
            revision,
            ..
        } => {
            let mut documents = Vec::new();
            for document in &source.documents {
                let Some((path, checksum, kind)) = file_document(document) else {
                    bail!("document kind is not supported by a git locator");
                };
                let url = git_raw_url(repository, revision, path)
                    .with_context(|| format!("derive raw URL for {path:?}"))?;
                let bytes = downloader
                    .fetch_verified(&url, checksum, MAX_DOCUMENT_BYTES)
                    .with_context(|| format!("fetch {path:?}"))?;
                let text = decode_utf8_document(&bytes, &url)?;
                documents.push(match kind {
                    FileDocumentKind::License => FetchedDocument::License { text },
                    FileDocumentKind::Notice => FetchedDocument::Notice {
                        label: path.to_owned(),
                        text,
                    },
                });
            }
            Ok(documents)
        }
        Locator::Package {
            name,
            version,
            url,
            sha256,
            ..
        } => {
            let archive = downloader
                .fetch_verified(url, sha256, MAX_ARCHIVE_BYTES)
                .with_context(|| format!("fetch package archive {name} {version}"))?;
            let wanted: BTreeSet<&str> = source
                .documents
                .iter()
                .filter_map(|document| file_document(document).map(|(path, _, _)| path))
                .collect();
            let files = read_tar_gz_files(&archive, &wanted, url)?;
            let mut documents = Vec::new();
            for document in &source.documents {
                let Some((path, checksum, kind)) = file_document(document) else {
                    bail!("document kind is not supported by a package locator");
                };
                let bytes = files
                    .get(path)
                    .with_context(|| format!("package archive {url} does not contain {path:?}"))?;
                verify_checksum(&format!("package document {path:?}"), bytes, checksum)?;
                let text = decode_utf8_document(bytes, path)?;
                documents.push(match kind {
                    FileDocumentKind::License => FetchedDocument::License { text },
                    FileDocumentKind::Notice => FetchedDocument::Notice {
                        label: path.to_owned(),
                        text,
                    },
                });
            }
            Ok(documents)
        }
        Locator::Standard {
            url: schema_url,
            sha256: schema_sha256,
            ..
        } => {
            downloader
                .fetch_verified(schema_url, schema_sha256, MAX_DOCUMENT_BYTES)
                .context("verify pinned schema document")?;
            let mut documents = Vec::new();
            for document in &source.documents {
                let Document::HtmlSection {
                    url,
                    sha256,
                    extracted_sha256,
                    heading,
                    end_marker,
                    charset,
                    line_width,
                } = document
                else {
                    bail!("document kind is not supported by a standard locator");
                };
                let bytes = downloader
                    .fetch_verified(url, sha256, MAX_DOCUMENT_BYTES)
                    .with_context(|| format!("fetch HTML notice section {heading:?}"))?;
                let text = extract_html_section(
                    &bytes,
                    heading,
                    end_marker,
                    charset,
                    *line_width,
                    extracted_sha256,
                )
                .with_context(|| format!("extract HTML notice section {heading:?} from {url}"))?;
                documents.push(FetchedDocument::Notice {
                    label: heading.to_owned(),
                    text,
                });
            }
            Ok(documents)
        }
    }
}

fn decode_utf8_document(bytes: &[u8], label: &str) -> Result<String> {
    let text = std::str::from_utf8(bytes).with_context(|| format!("{label} is not valid UTF-8"))?;
    let normalized = normalize_document_text(text);
    ensure!(
        !normalized.trim().is_empty(),
        "downloaded document {label} is empty"
    );
    Ok(normalized)
}

fn normalize_document_text(text: &str) -> String {
    let text = text.trim_start_matches('\u{feff}');
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.trim_end_matches('\n').to_owned()
}

struct BoundedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read: 0,
            limit,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.read >= self.limit {
            let mut probe = [0_u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            return Err(std::io::Error::other(format!(
                "decompressed package archive exceeds the {}-byte limit",
                self.limit
            )));
        }
        let remaining = (self.limit - self.read).min(buffer.len() as u64) as usize;
        let count = self.inner.read(&mut buffer[..remaining])?;
        self.read += count as u64;
        Ok(count)
    }
}

fn read_tar_gz_files(
    archive: &[u8],
    wanted: &BTreeSet<&str>,
    url: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    read_tar_gz_files_with_limits(
        archive,
        wanted,
        url,
        MAX_ARCHIVE_ENTRIES,
        MAX_DECOMPRESSED_ARCHIVE_BYTES,
    )
}

fn read_tar_gz_files_with_limits(
    archive: &[u8],
    wanted: &BTreeSet<&str>,
    url: &str,
    max_entries: usize,
    max_decompressed_bytes: u64,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let decoder = GzDecoder::new(archive);
    let mut tar = Archive::new(BoundedReader::new(decoder, max_decompressed_bytes));
    let mut files = BTreeMap::new();
    let entries = tar
        .entries()
        .with_context(|| format!("read package archive {url} as gzip-compressed tar"))?;
    let mut entry_count = 0_usize;
    for entry in entries {
        entry_count += 1;
        ensure!(
            entry_count <= max_entries,
            "package archive {url} exceeds the {max_entries}-entry limit"
        );
        let entry = entry.with_context(|| format!("read an entry from package archive {url}"))?;
        let is_file = entry.header().entry_type().is_file();
        let path = entry
            .path()
            .with_context(|| format!("read an entry path from package archive {url}"))?;
        let Some(path) = path.to_str() else {
            continue;
        };
        let path = path.strip_prefix("./").unwrap_or(path);
        if !is_file {
            ensure!(
                safe_archive_directory_path(path),
                "package archive {url} contains unsafe entry path {path:?}"
            );
            continue;
        }
        ensure!(
            safe_archive_file_path(path),
            "package archive {url} contains unsafe entry path {path:?}"
        );
        if !wanted.contains(path) {
            continue;
        }
        let path = path.to_owned();
        ensure!(
            !files.contains_key(&path),
            "package archive {url} contains duplicate entry {path:?}"
        );
        let mut body = Vec::new();
        entry
            .take(MAX_DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .with_context(|| format!("read {path:?} from package archive {url}"))?;
        ensure!(
            body.len() <= MAX_DOCUMENT_BYTES,
            "entry {path:?} in package archive {url} exceeds the {MAX_DOCUMENT_BYTES}-byte limit"
        );
        ensure!(
            !body.is_empty(),
            "entry {path:?} in package archive {url} is empty"
        );
        files.insert(path, body);
    }
    Ok(files)
}

fn safe_archive_file_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
}

fn safe_archive_directory_path(path: &str) -> bool {
    if path.starts_with('/') || path.contains('\\') {
        return false;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    path.is_empty() || path == "." || safe_archive_file_path(path)
}

fn extract_html_section(
    bytes: &[u8],
    heading: &str,
    end_marker: &str,
    charset: &str,
    line_width: usize,
    expected_sha256: &str,
) -> Result<String> {
    let encoding = Encoding::for_label(charset.as_bytes())
        .with_context(|| format!("unsupported character encoding {charset:?}"))?;
    let (decoded, _, had_errors) = encoding.decode(bytes);
    ensure!(!had_errors, "HTML document is not valid {charset} text");
    let heading = heading.trim();
    let heading_position = decoded
        .rfind(heading)
        .with_context(|| format!("HTML document is missing heading anchor {heading:?}"))?;
    let start = decoded[..heading_position]
        .rfind("<p")
        .with_context(|| format!("heading anchor {heading:?} is not inside a paragraph"))?;
    ensure!(
        matches!(
            decoded.as_bytes().get(start + 2),
            Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')
        ),
        "heading anchor {heading:?} is not inside a paragraph"
    );
    let end_position = decoded[heading_position..]
        .find(end_marker)
        .map(|offset| heading_position + offset)
        .with_context(|| format!("HTML document is missing end marker {end_marker:?}"))?;
    let close = decoded[end_position..]
        .find("</p>")
        .map(|offset| end_position + offset)
        .with_context(|| format!("end marker {end_marker:?} is not inside a paragraph"))?;
    let fragment = &decoded[start..close + "</p>".len()];
    let paragraphs = html_paragraphs(fragment)?;
    ensure!(
        !paragraphs.is_empty(),
        "HTML section {heading:?} contains no text paragraphs"
    );
    let extracted = paragraphs
        .iter()
        .map(|paragraph| wrap_paragraph(paragraph, line_width))
        .collect::<Vec<_>>()
        .join("\n\n");
    verify_checksum(
        "extracted HTML section",
        extracted.as_bytes(),
        expected_sha256,
    )?;
    Ok(extracted)
}

fn html_paragraphs(fragment: &str) -> Result<Vec<String>> {
    let mut paragraphs = Vec::new();
    let mut current = String::new();
    let mut in_paragraph = false;
    let mut index = 0;
    while index < fragment.len() {
        if fragment.as_bytes()[index] == b'<' {
            let remainder = &fragment[index..];
            let Some(end) = remainder.find('>') else {
                bail!("unterminated HTML tag in extracted section");
            };
            let tag = &remainder[1..end];
            let tag_name = tag
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            match tag_name.as_str() {
                "p" => {
                    ensure!(!in_paragraph, "nested paragraph in extracted HTML section");
                    in_paragraph = true;
                    current.clear();
                }
                "/p" => {
                    ensure!(
                        in_paragraph,
                        "closing paragraph without an opening paragraph"
                    );
                    in_paragraph = false;
                    let normalized = current.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !normalized.is_empty() {
                        paragraphs.push(normalized);
                    }
                    current.clear();
                }
                "br" if in_paragraph => current.push(' '),
                _ => {}
            }
            index += end + 1;
        } else {
            let remainder = &fragment[index..];
            let end = remainder.find('<').unwrap_or(remainder.len());
            if in_paragraph {
                current.push_str(&unescape_html(&remainder[..end]));
            }
            index += end;
        }
    }
    ensure!(
        !in_paragraph,
        "unterminated paragraph in extracted HTML section"
    );
    Ok(paragraphs)
}

fn unescape_html(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut remainder = text;
    while let Some(position) = remainder.find('&') {
        result.push_str(&remainder[..position]);
        remainder = &remainder[position..];
        let Some(end) = remainder.find(';') else {
            result.push('&');
            remainder = &remainder[1..];
            continue;
        };
        if let Some(character) = decode_entity(&remainder[1..end]) {
            result.push(character);
            remainder = &remainder[end + 1..];
        } else {
            result.push('&');
            remainder = &remainder[1..];
        }
    }
    result.push_str(remainder);
    result
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "nbsp" => Some('\u{a0}'),
        value if value.starts_with("#x") || value.starts_with("#X") => {
            u32::from_str_radix(&value[2..], 16)
                .ok()
                .and_then(char::from_u32)
        }
        value if value.starts_with('#') => value[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

fn wrap_paragraph(paragraph: &str, width: usize) -> String {
    let mut result = String::new();
    let mut line_width = 0;
    for word in paragraph.split_whitespace() {
        let word_width = word.chars().count();
        if line_width == 0 {
            result.push_str(word);
            line_width = word_width;
        } else if line_width + 1 + word_width <= width {
            result.push(' ');
            result.push_str(word);
            line_width += 1 + word_width;
        } else {
            result.push('\n');
            result.push_str(word);
            line_width = word_width;
        }
    }
    result
}

pub(crate) fn generate(target: &str) -> Result<String> {
    ensure!(
        TARGETS.contains(&target),
        "unsupported release target {target:?}"
    );
    let manifest = read_manifest(Path::new(NOTICE_MANIFEST))?;
    let fetcher = HttpFetcher::new();
    let cache = Cache::from_env();
    let sources = collect_notice_sections(&manifest, &Downloader::new(&fetcher, &cache))?;
    let temporary = tempfile::tempdir()?;
    let report_path = temporary.path().join("licenses.json");
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "about",
            "generate",
            "--manifest-path",
            "crates/hapx/Cargo.toml",
        ])
        .args(["--config", "xtask/about.toml", "--target", target])
        .args(["--locked", "--fail", "--format", "json", "--output-file"])
        .arg(&report_path);
    if env::var("CARGO_NET_OFFLINE").is_ok_and(|value| value == "true") {
        cargo.arg("--offline");
    }
    run(&mut cargo).context("generate dependency licenses with cargo-about 0.9.3")?;

    let report: Report = serde_json::from_slice(&fs::read(report_path)?)
        .context("read cargo-about license report")?;
    render(&sources, Some(&report), target)
}

#[derive(Deserialize)]
struct Report {
    licenses: Vec<ReportLicense>,
}

#[derive(Deserialize)]
struct ReportLicense {
    id: String,
    name: String,
    text: String,
    used_by: Vec<UsedBy>,
}

#[derive(Deserialize)]
struct UsedBy {
    #[serde(rename = "crate")]
    package: Package,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
}

fn render(sources: &NoticeSections, report: Option<&Report>, target: &str) -> Result<String> {
    let mut notice = String::new();
    writeln!(notice, "Third-party licenses and notices\nTarget: {target}")?;
    for section in &sources.licenses {
        write_license_section(&mut notice, section)?;
    }
    let mut notices = sources.notices.clone();
    if let Some(report) = report {
        append_cargo_report(&mut notice, report, &mut notices)?;
    }
    write_notice_sections(&mut notice, &notices)?;
    Ok(notice)
}

fn append_cargo_report(
    notice: &mut String,
    report: &Report,
    notices: &mut Vec<NoticeSection>,
) -> Result<()> {
    let mut packages = BTreeMap::new();
    for license in &report.licenses {
        let mut used_by = BTreeSet::new();
        for package in license.used_by.iter().map(|used| &used.package) {
            let Some(source) = &package.source else {
                continue;
            };
            let key = (package.name.as_str(), package.version.as_str());
            if used_by.insert(key) {
                packages.entry(key).or_insert((package, source));
            }
        }
        if used_by.is_empty() {
            continue;
        }

        let section = LicenseSection {
            label: format!("{} ({})", license.name, license.id),
            applies_to: used_by
                .into_iter()
                .map(|(name, version)| format!("{name} {version}"))
                .collect(),
            text: license.text.clone(),
        };
        write_license_section(notice, &section)?;
    }
    ensure!(
        !packages.is_empty(),
        "cargo-about reported no third-party licenses"
    );

    writeln!(notice, "\nThird-party source packages")?;
    for ((name, version), (_, source)) in &packages {
        if source.as_str() == "registry+https://github.com/rust-lang/crates.io-index" {
            writeln!(
                notice,
                "- {name} {version}: https://crates.io/crates/{name}/{version}"
            )?;
        }
    }

    for ((name, version), (package, _)) in &packages {
        let directory = package
            .manifest_path
            .parent()
            .context("dependency manifest has no parent")?;
        for path in notice_files(directory)? {
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid NOTICE filename")?;
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read {name} {version} {filename}"))?;
            notices.push(NoticeSection {
                identity: format!("{name} {version}"),
                document: filename.to_owned(),
                text,
            });
        }
    }
    Ok(())
}

fn notice_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut notices = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(|name| {
            ["NOTICE", "NOTICE.txt", "NOTICE.md"]
                .iter()
                .any(|expected| name.eq_ignore_ascii_case(expected))
        }) && entry.file_type()?.is_file()
        {
            notices.push(entry.path());
        }
    }
    notices.sort_unstable();
    Ok(notices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::TcpListener;
    use std::thread;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    const MANIFEST: &str = include_str!("../notice.toml");
    const TEST_REPOSITORY: &str = "https://github.com/example/example";
    const TEST_REVISION: &str = "0000000000000000000000000000000000000000";
    const TEST_GIT_IDENTITY: &str = "example/example — https://github.com/example/example — 0000000000000000000000000000000000000000";
    const TEST_TARGET: &str = "aarch64-apple-darwin";
    const TEST_LICENSE: &[u8] = b"Example license\nSecond line\n";
    const OASIS_EXPECTED_SHA256: &str =
        "f1525cf4f1ec29cbd806152f8a45685ba5b2b3d6ad289423e1f60b969eccf66a";

    #[derive(Default)]
    struct MockFetcher {
        responses: BTreeMap<String, Result<Vec<u8>, String>>,
        requests: RefCell<Vec<String>>,
    }

    impl MockFetcher {
        fn new() -> Self {
            Self::default()
        }

        fn ok(mut self, url: &str, body: impl Into<Vec<u8>>) -> Self {
            self.responses.insert(url.to_owned(), Ok(body.into()));
            self
        }

        fn requests(&self) -> usize {
            self.requests.borrow().len()
        }
    }

    impl Fetcher for MockFetcher {
        fn get(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
            self.requests.borrow_mut().push(url.to_owned());
            match self.responses.get(url) {
                Some(Ok(bytes)) if bytes.len() <= max_bytes => Ok(bytes.clone()),
                Some(Ok(bytes)) => bail!(
                    "mock response for {url} is {} bytes, exceeding {max_bytes}",
                    bytes.len()
                ),
                Some(Err(message)) => bail!("{message}"),
                None => bail!("mock fetcher has no response for {url}"),
            }
        }
    }

    fn test_url(path: &str) -> String {
        git_raw_url(TEST_REPOSITORY, TEST_REVISION, path).expect("test raw URL")
    }

    fn source_block(id: &str, documents: &[(&str, &[u8])]) -> String {
        let documents = documents
            .iter()
            .map(|(path, bytes)| {
                format!(
                    "  {{ kind = \"license_file\", path = {path:?}, sha256 = \"{}\" }},",
                    sha256_hex(bytes)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            r#"[[sources]]
id = "{id}"
license = "MIT"
locator = {{ kind = "git", repository = "{TEST_REPOSITORY}", revision = "{TEST_REVISION}" }}
documents = [
{documents}
]
"#
        )
    }

    fn git_manifest(documents: &[(&str, &[u8])]) -> String {
        format!("schema = 1\n\n{}", source_block("example", documents))
    }

    fn render_with_mock(manifest: &str, fetcher: &MockFetcher) -> Result<String> {
        let manifest = parse_manifest(manifest)?;
        let directory = tempfile::tempdir()?;
        let cache = Cache::new(directory.path().join("cache"));
        render_parsed_with_downloader(&manifest, &Downloader::new(fetcher, &cache))
    }

    fn render_parsed_with_downloader(
        manifest: &Manifest,
        downloader: &Downloader<'_>,
    ) -> Result<String> {
        let sections = collect_notice_sections(manifest, downloader)?;
        render(&sections, None, TEST_TARGET)
    }

    fn render_error(manifest: &str) -> String {
        format!(
            "{:#}",
            parse_manifest(manifest).expect_err("manifest must be rejected")
        )
    }

    #[test]
    fn checked_in_manifest_is_metadata_only_and_has_expected_sources() -> Result<()> {
        let manifest = parse_manifest(MANIFEST)?;
        let ids: Vec<_> = manifest
            .sources
            .iter()
            .map(|source| source.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "deveco-cli",
                "oxc",
                "oxc-ets-fork",
                "zed",
                "tree-sitter-json5",
                "oasis-sarif-2-1"
            ]
        );
        assert_eq!(manifest.sources[0].license, "Apache-2.0");
        let license_ids: Vec<_> = manifest
            .sources
            .iter()
            .map(|source| source.license.as_str())
            .collect();
        assert_eq!(
            license_ids,
            [
                "Apache-2.0",
                "MIT",
                "MIT",
                "GPL-3.0-or-later",
                "MIT",
                "RF on RAND Terms",
            ]
        );

        let raw: toml::Value = toml::from_str(MANIFEST)?;
        let top = raw.as_table().expect("top-level table");
        assert_eq!(top.len(), 2);
        assert!(top.contains_key("schema"));
        assert!(top.contains_key("sources"));
        assert!(!top.contains_key("licenses"));
        assert!(!MANIFEST.contains("[[licenses]]"));
        assert!(!MANIFEST.contains("Permission is hereby granted"));
        assert!(!MANIFEST.contains("GNU GENERAL PUBLIC LICENSE"));
        let allowed_source_keys = ["documents", "id", "license", "locator"];
        for source in raw["sources"].as_array().expect("sources array") {
            let keys: BTreeSet<_> = source
                .as_table()
                .expect("source table")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, BTreeSet::from(allowed_source_keys));
        }
        assert!(
            !MANIFEST
                .lines()
                .any(|line| line.trim_start().starts_with("paths ="))
        );
        for removed_field in ["usage =", "branch =", "role ="] {
            assert!(
                !MANIFEST.contains(removed_field),
                "manifest must not contain {removed_field:?}"
            );
        }
        let oasis = manifest
            .sources
            .iter()
            .find(|source| source.id == "oasis-sarif-2-1")
            .expect("OASIS source");
        let Document::HtmlSection {
            extracted_sha256, ..
        } = &oasis.documents[0]
        else {
            panic!("OASIS source must use html_section");
        };
        assert!(
            oasis
                .documents
                .iter()
                .all(|document| matches!(document, Document::HtmlSection { .. }))
        );
        assert_eq!(extracted_sha256, OASIS_EXPECTED_SHA256);

        Ok(())
    }

    #[test]
    fn manifest_validation_rejects_inline_legal_text_and_malformed_metadata() {
        let base = git_manifest(&[("LICENSE", TEST_LICENSE)]);
        let license_sha = sha256_hex(TEST_LICENSE);
        let git_locator = format!(
            r#"{{ kind = "git", repository = "{TEST_REPOSITORY}", revision = "{TEST_REVISION}" }}"#
        );
        let git_locator_with_branch = format!(
            r#"{{ kind = "git", repository = "{TEST_REPOSITORY}", revision = "{TEST_REVISION}", branch = "main" }}"#
        );
        let git_locator_with_role = format!(
            r#"{{ kind = "git", repository = "{TEST_REPOSITORY}", revision = "{TEST_REVISION}", role = "test snapshot" }}"#
        );
        let cases = [
            (
                "schema = 1".to_owned(),
                "schema = 2".to_owned(),
                "unsupported notice manifest schema version 2",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"MIT\"\nmystery = true".to_owned(),
                "unknown field `mystery`",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"MIT\"\ntext = \"copied legal text\"".to_owned(),
                "unknown field `text`",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"MIT\"\nusage = \"Editorial usage.\"".to_owned(),
                "unknown field `usage`",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"MIT\"\nheading = \"Example\"".to_owned(),
                "unknown field `heading`",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"MIT\"\nlicense_name = \"MIT License\"".to_owned(),
                "unknown field `license_name`",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"MIT\"\npaths = [\"xtask/Cargo.toml\"]".to_owned(),
                "unknown field `paths`",
            ),
            (
                "schema = 1".to_owned(),
                "schema = 1\nlicenses = []".to_owned(),
                "unknown field `licenses`",
            ),
            (
                "kind = \"git\"".to_owned(),
                "kind = \"svn\"".to_owned(),
                "unknown variant `svn`",
            ),
            (
                "kind = \"license_file\"".to_owned(),
                "kind = \"inline_text\"".to_owned(),
                "unknown variant `inline_text`",
            ),
            (
                git_locator.clone(),
                git_locator_with_branch,
                "unknown field `branch`",
            ),
            (
                git_locator.clone(),
                git_locator_with_role,
                "unknown field `role`",
            ),
            (
                TEST_REVISION.to_owned(),
                "not-a-revision".to_owned(),
                "40 lowercase hexadecimal characters",
            ),
            (
                license_sha.clone(),
                "abc".to_owned(),
                "64 lowercase hexadecimal characters",
            ),
            (
                "path = \"LICENSE\"".to_owned(),
                "path = \"../LICENSE\"".to_owned(),
                "normalized repository-relative path without `.` or `..`",
            ),
            (
                "license = \"MIT\"".to_owned(),
                "license = \"\"".to_owned(),
                "license identifier must not be empty",
            ),
            (
                TEST_REPOSITORY.to_owned(),
                "https://github.com:notaport/example/example".to_owned(),
                "must be a valid HTTPS URL",
            ),
            (
                TEST_REPOSITORY.to_owned(),
                "https://./example".to_owned(),
                "must be a valid HTTPS URL",
            ),
            (
                TEST_REPOSITORY.to_owned(),
                "https://-bad.example/example/example".to_owned(),
                "must be a valid HTTPS URL",
            ),
            (
                TEST_REPOSITORY.to_owned(),
                "https://exa mple.com/example/example".to_owned(),
                "must not contain whitespace or control characters",
            ),
            (
                TEST_REPOSITORY.to_owned(),
                "https://github.com/\\u0007/example/example".to_owned(),
                "must not contain whitespace or control characters",
            ),
            (
                TEST_REPOSITORY.to_owned(),
                "https://example.com/example/example".to_owned(),
                "unsupported git repository host",
            ),
        ];
        for (from, to, expected) in cases {
            assert_eq!(
                base.matches(&from).count(),
                1,
                "ambiguous replacement {from:?}"
            );
            let invalid = base.replacen(&from, &to, 1);
            let error = render_error(&invalid);
            assert!(
                error.contains(expected),
                "error {error:?} should contain {expected:?}"
            );
        }

        let missing_field = base.replace("license = \"MIT\"\n", "");
        let error = render_error(&missing_field);
        assert!(error.contains("missing field `license`"), "{error}");

        let duplicate = format!(
            "{base}\n{}",
            source_block("example", &[("LICENSE", TEST_LICENSE)])
        );
        let error = render_error(&duplicate);
        assert!(error.contains("duplicate source id \"example\""), "{error}");

        let uppercase_digest = base.replacen(&license_sha, &license_sha.to_ascii_uppercase(), 1);
        let error = render_error(&uppercase_digest);
        assert!(
            error.contains("64 lowercase hexadecimal characters"),
            "{error}"
        );
        let uppercase_revision = base.replacen(TEST_REVISION, &"A".repeat(40), 1);
        let error = render_error(&uppercase_revision);
        assert!(
            error.contains("40 lowercase hexadecimal characters"),
            "{error}"
        );
    }

    #[test]
    fn rendering_is_deterministic_grouped_and_line_ending_normalized() -> Result<()> {
        let lf = b"Example license\nSecond line\n";
        let crlf = b"Example license\r\nSecond line\r\n";
        let url = test_url("LICENSE");
        let lf_manifest = git_manifest(&[("LICENSE", lf)]);
        let crlf_manifest = git_manifest(&[("LICENSE", crlf)]);
        let lf_fetcher = MockFetcher::new().ok(&url, lf);
        let crlf_fetcher = MockFetcher::new().ok(&url, crlf);
        let lf_notice = render_with_mock(&lf_manifest, &lf_fetcher)?;
        let crlf_notice = render_with_mock(&crlf_manifest, &crlf_fetcher)?;
        assert_eq!(lf_notice, crlf_notice);
        assert_eq!(
            lf_notice,
            render_with_mock(&lf_manifest, &MockFetcher::new().ok(&url, lf))?
        );
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nMIT\nApplies to:\n- {TEST_GIT_IDENTITY}\n\nExample license\nSecond line\n"
        );
        assert_eq!(lf_notice, expected);
        for omitted in [
            "Project Repository:",
            "Reference Revision:",
            "Branch:",
            "Role:",
            "Example usage.",
            "--- License text",
            "GENERATED",
            "DO NOT EDIT",
            "Generated by xtask",
        ] {
            assert!(
                !lf_notice.contains(omitted),
                "rendered NOTICE must not contain {omitted:?}"
            );
        }
        assert!(!lf_notice.contains(&"=".repeat(80)));
        assert!(!lf_notice.contains('\r'));
        assert!(lf_notice.ends_with("Second line\n"));
        assert!(!lf_notice.ends_with("\n\n"));

        let second_repository = "https://github.com/example/other";
        let second =
            source_block("second", &[("LICENSE", lf)]).replace(TEST_REPOSITORY, second_repository);
        let two_sources = format!(
            "schema = 1\n\n{}\n{second}",
            source_block("first", &[("LICENSE", lf)])
        );
        let fetcher = MockFetcher::new().ok(&url, lf).ok(
            &git_raw_url(second_repository, TEST_REVISION, "LICENSE")?,
            lf,
        );
        let notice = render_with_mock(&two_sources, &fetcher)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nMIT\nApplies to:\n- {TEST_GIT_IDENTITY}\n- example/other — {second_repository} — {TEST_REVISION}\n\nExample license\nSecond line\n"
        );
        assert_eq!(notice, expected);
        Ok(())
    }

    #[test]
    fn git_identities_derive_owner_repo_link_and_pin_for_both_providers() -> Result<()> {
        for (repository, owner_repo) in [
            ("https://github.com/oxc-project/oxc", "oxc-project/oxc"),
            (
                "https://gitcode.com/openharmony-sig/deveco-cli",
                "openharmony-sig/deveco-cli",
            ),
        ] {
            let manifest =
                git_manifest(&[("LICENSE", TEST_LICENSE)]).replace(TEST_REPOSITORY, repository);
            let url = git_raw_url(repository, TEST_REVISION, "LICENSE")?;
            let notice = render_with_mock(&manifest, &MockFetcher::new().ok(&url, TEST_LICENSE))?;
            let expected = format!(
                "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nMIT\nApplies to:\n- {owner_repo} — {repository} — {TEST_REVISION}\n\nExample license\nSecond line\n"
            );
            assert_eq!(notice, expected);
        }
        Ok(())
    }

    #[test]
    fn different_license_texts_receive_separate_license_sections() -> Result<()> {
        let first = b"First MIT license text\n";
        let second = b"Second MIT license text\n";
        let second_repository = "https://github.com/example/other";
        let second_source = source_block("second", &[("LICENSE-OTHER", second)])
            .replace(TEST_REPOSITORY, second_repository);
        let manifest = format!(
            "schema = 1\n\n{}\n{}",
            source_block("first", &[("LICENSE", first)]),
            second_source
        );
        let fetcher = MockFetcher::new().ok(&test_url("LICENSE"), first).ok(
            &git_raw_url(second_repository, TEST_REVISION, "LICENSE-OTHER")?,
            second,
        );
        let notice = render_with_mock(&manifest, &fetcher)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nMIT\nApplies to:\n- {TEST_GIT_IDENTITY}\n\nFirst MIT license text\n\nMIT\nApplies to:\n- example/other — {second_repository} — {TEST_REVISION}\n\nSecond MIT license text\n"
        );
        assert_eq!(notice, expected);
        Ok(())
    }

    #[test]
    fn identical_texts_with_different_license_identifiers_do_not_merge() -> Result<()> {
        let second_repository = "https://github.com/example/other";
        let first = source_block("first", &[("LICENSE", TEST_LICENSE)]);
        let second = source_block("second", &[("LICENSE", TEST_LICENSE)])
            .replace("license = \"MIT\"", "license = \"MIT-OTHER\"")
            .replace(TEST_REPOSITORY, second_repository);
        let manifest = format!("schema = 1\n\n{first}\n{second}");
        let url = test_url("LICENSE");
        let fetcher = MockFetcher::new().ok(&url, TEST_LICENSE).ok(
            &git_raw_url(second_repository, TEST_REVISION, "LICENSE")?,
            TEST_LICENSE,
        );
        let notice = render_with_mock(&manifest, &fetcher)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nMIT\nApplies to:\n- {TEST_GIT_IDENTITY}\n\nExample license\nSecond line\n\nMIT-OTHER\nApplies to:\n- example/other — {second_repository} — {TEST_REVISION}\n\nExample license\nSecond line\n"
        );
        assert_eq!(notice, expected);
        Ok(())
    }

    #[test]
    fn manual_notice_documents_use_dependency_notice_format() -> Result<()> {
        let license = b"Example license\nSecond line\n";
        let notice_text = b"Upstream notice\nSecond notice line\n";
        let manifest = format!(
            r#"schema = 1

[[sources]]
id = "example"
license = "Apache-2.0"
locator = {{ kind = "git", repository = "{TEST_REPOSITORY}", revision = "{TEST_REVISION}" }}
documents = [
  {{ kind = "notice_file", path = "NOTICE", sha256 = "{}" }},
  {{ kind = "license_file", path = "LICENSE", sha256 = "{}" }},
]
"#,
            sha256_hex(notice_text),
            sha256_hex(license)
        );
        let fetcher = MockFetcher::new()
            .ok(&test_url("NOTICE"), notice_text)
            .ok(&test_url("LICENSE"), license);
        let notice = render_with_mock(&manifest, &fetcher)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nApache-2.0\nApplies to:\n- {TEST_GIT_IDENTITY}\n\nExample license\nSecond line\n\nDependency notices\n\n{TEST_GIT_IDENTITY} — NOTICE\n\nUpstream notice\nSecond notice line\n"
        );
        assert_eq!(notice, expected);
        assert!(!notice.contains("--- Notice text"));
        Ok(())
    }

    #[test]
    fn every_fetch_failure_is_fatal_and_never_omits_a_source_or_license() {
        let document = b"Example license\n";
        let manifest = git_manifest(&[("LICENSE", document)]);
        let url = test_url("LICENSE");

        let missing = render_with_mock(&manifest, &MockFetcher::new()).unwrap_err();
        assert!(
            format!("{missing:#}").contains("mock fetcher has no response"),
            "{missing:#}"
        );

        let empty = render_with_mock(&manifest, &MockFetcher::new().ok(&url, b"")).unwrap_err();
        assert!(format!("{empty:#}").contains("is empty"), "{empty:#}");

        let corrupt = render_with_mock(
            &manifest,
            &MockFetcher::new().ok(&url, b"Different license\n"),
        )
        .unwrap_err();
        assert!(
            format!("{corrupt:#}").contains("checksum mismatch"),
            "{corrupt:#}"
        );

        let whitespace = b" \r\n\t\n";
        let whitespace_manifest = git_manifest(&[("LICENSE", whitespace)]);
        let whitespace_error = render_with_mock(
            &whitespace_manifest,
            &MockFetcher::new().ok(&url, whitespace),
        )
        .unwrap_err();
        assert!(
            format!("{whitespace_error:#}").contains("is empty"),
            "{whitespace_error:#}"
        );
    }

    #[test]
    fn cache_is_checksum_verified_and_avoids_refetching() -> Result<()> {
        let manifest = parse_manifest(&git_manifest(&[("LICENSE", TEST_LICENSE)]))?;
        let url = test_url("LICENSE");
        let directory = tempfile::tempdir()?;
        let cache = Cache::new(directory.path().join("cache"));

        let first = MockFetcher::new().ok(&url, TEST_LICENSE);
        let first_notice =
            render_parsed_with_downloader(&manifest, &Downloader::new(&first, &cache))?;
        assert_eq!(first.requests(), 1);
        let cache_entries = fs::read_dir(&cache.directory)?.collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(cache_entries.len(), 1);
        assert!(
            cache_entries[0]
                .file_name()
                .to_string_lossy()
                .ends_with(".bin")
        );

        let offline = MockFetcher::new();
        let cached_notice =
            render_parsed_with_downloader(&manifest, &Downloader::new(&offline, &cache))?;
        assert_eq!(cached_notice, first_notice);
        assert_eq!(offline.requests(), 0);

        fs::write(cache.path(&url, &sha256_hex(TEST_LICENSE)), b"corrupt")?;
        let unused = MockFetcher::new().ok(&url, TEST_LICENSE);
        let error = render_parsed_with_downloader(&manifest, &Downloader::new(&unused, &cache))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("notice cache checksum mismatch"),
            "{error:#}"
        );
        assert_eq!(unused.requests(), 0);
        Ok(())
    }

    #[test]
    fn cache_store_uses_a_temporary_entry_and_cleans_it_after_persist_failure() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cache = Cache::new(directory.path().join("cache"));
        let url = "https://example.com/document";
        let expected = sha256_hex(TEST_LICENSE);
        cache.store(url, &expected, TEST_LICENSE)?;
        let path = cache.path(url, &expected);
        assert_eq!(fs::read(&path)?, TEST_LICENSE);
        assert_eq!(fs::read_dir(&cache.directory)?.count(), 1);

        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        let error = cache.store(url, &expected, TEST_LICENSE).unwrap_err();
        assert!(
            format!("{error:#}").contains("persist notice cache entry"),
            "{error:#}"
        );
        drop(error);
        assert_eq!(fs::read_dir(&cache.directory)?.count(), 1);
        assert!(path.is_dir());
        Ok(())
    }

    fn local_http_response(status: &str, body: &[u8]) -> (String, thread::JoinHandle<()>) {
        local_http_response_with_length(status, body, true)
    }

    fn local_http_response_with_length(
        status: &str,
        body: &[u8],
        include_content_length: bool,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let address = listener.local_addr().expect("local address");
        let status = status.to_owned();
        let body = body.to_vec();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let header = if include_content_length {
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
            } else {
                format!("HTTP/1.0 {status}\r\nConnection: close\r\n\r\n")
            };
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        });
        (format!("http://{address}/document"), handle)
    }

    #[test]
    fn http_fetcher_checks_status_size_and_transport_errors() {
        let fetcher = HttpFetcher::insecure_local_with_timeouts(
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );

        let (url, handle) = local_http_response("200 OK", b"license body");
        assert_eq!(
            fetcher.get(&url, 1024).expect("HTTP success"),
            b"license body"
        );
        handle.join().expect("server thread");

        let (url, handle) = local_http_response("404 Not Found", b"missing");
        let error = fetcher.get(&url, 1024).unwrap_err();
        assert!(
            format!("{error:#}").contains("HTTP status 404"),
            "{error:#}"
        );
        handle.join().expect("server thread");

        let (url, handle) = local_http_response("200 OK", b"too large");
        let error = fetcher.get(&url, 4).unwrap_err();
        assert!(format!("{error:#}").contains("limit"), "{error:#}");
        handle.join().expect("server thread");

        let (url, handle) = local_http_response_with_length("200 OK", b"too large", false);
        let error = fetcher.get(&url, 4).unwrap_err();
        assert!(format!("{error:#}").contains("limit"), "{error:#}");
        handle.join().expect("server thread");

        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve port");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        let error = fetcher
            .get(&format!("http://{address}/document"), 1024)
            .unwrap_err();
        assert!(format!("{error:#}").contains("network error"), "{error:#}");
    }

    fn local_https_configs() -> (std::sync::Arc<rustls::ServerConfig>, rustls::ClientConfig) {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let certificate = certified.cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let server = rustls::ServerConfig::builder_with_provider(std::sync::Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key.into())
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(certificate.to_vec()))
            .unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (std::sync::Arc::new(server), client)
    }

    #[test]
    fn production_http_fetcher_rejects_plain_http_and_redirect_downgrade() {
        let fetcher = HttpFetcher::with_timeouts(
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve local port");
        let address = listener.local_addr().expect("local address");
        drop(listener);
        let error = fetcher
            .get(&format!("http://{address}/document"), 1024)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("https_only"),
            "plain HTTP was not rejected by production transport: {error:#}"
        );

        let (server_config, client_config) = local_https_configs();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local TLS server");
        let address = listener.local_addr().expect("local TLS address");
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept TLS connection");
            let connection =
                rustls::ServerConnection::new(std::sync::Arc::clone(&server_config)).unwrap();
            let mut tls = rustls::StreamOwned::new(connection, stream);
            let mut request = [0_u8; 4096];
            let _ = tls.read(&mut request);
            let response = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/insecure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = tls.write_all(response.as_bytes());
            let _ = tls.flush();
        });
        let fetcher = HttpFetcher::with_tls_config(
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
            std::sync::Arc::new(client_config),
        );
        let error = fetcher
            .get(&format!("https://localhost:{}/start", address.port()), 1024)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("https_only"),
            "HTTPS-to-HTTP redirect was not rejected by production transport: {error:#}"
        );
        handle.join().expect("TLS server thread");
    }

    #[test]
    fn html_section_extraction_handles_entities_encoding_wrapping_and_errors() -> Result<()> {
        let html = b"<p class=Heading><a name=x>Section Heading</a></p>\r\n\
<p>Copyright \xA9 2026 Example.</p>\r\n\
<p>Alpha &quot;beta&quot; &amp; gamma.</p>\r\n\
<p>This is a long paragraph for checking the wrapper.</p>\r\n\
<p>End marker here.</p>";
        let expected = "Section Heading\n\nCopyright © 2026 Example.\n\nAlpha \"beta\" & gamma.\n\nThis is a long paragraph for checking the wrapper.\n\nEnd marker here.";
        let expected_hash = sha256_hex(expected.as_bytes());
        assert_eq!(
            extract_html_section(
                html,
                "Section Heading",
                "End marker here.",
                "windows-1252",
                79,
                &expected_hash,
            )?,
            expected
        );
        assert_eq!(
            wrap_paragraph("This is a long line for wrapping.", 20),
            "This is a long line\nfor wrapping."
        );

        let missing_heading = extract_html_section(
            html,
            "Missing Heading",
            "End marker here.",
            "windows-1252",
            79,
            &expected_hash,
        )
        .unwrap_err();
        assert!(format!("{missing_heading:#}").contains("missing heading anchor"));

        let missing_end = extract_html_section(
            html,
            "Section Heading",
            "Missing marker.",
            "windows-1252",
            79,
            &expected_hash,
        )
        .unwrap_err();
        assert!(format!("{missing_end:#}").contains("missing end marker"));

        let bad_hash = extract_html_section(
            html,
            "Section Heading",
            "End marker here.",
            "windows-1252",
            79,
            &"0".repeat(64),
        )
        .unwrap_err();
        assert!(format!("{bad_hash:#}").contains("extracted HTML section checksum mismatch"));
        Ok(())
    }

    #[test]
    fn oasis_html_section_renders_as_dependency_notice_not_license_block() -> Result<()> {
        let schema = b"{\"type\":\"object\"}";
        let html = b"<p class=Heading><a name=x>Section Heading</a></p>\n<p>Body text.</p>\n<p>End marker here.</p>";
        let extracted = "Section Heading\n\nBody text.\n\nEnd marker here.";
        let manifest = format!(
            r#"schema = 1

[[sources]]
id = "oasis-sarif-2-1"
license = "RF on RAND Terms"
locator = {{ kind = "standard", url = "https://example.com/schema.json", version = "2.1.0-errata01-os", sha256 = "{}" }}
documents = [
  {{ kind = "html_section", url = "https://example.com/spec.html", sha256 = "{}", extracted_sha256 = "{}", heading = "Section Heading", end_marker = "End marker here.", charset = "windows-1252", line_width = 79 }},
]
"#,
            sha256_hex(schema),
            sha256_hex(html),
            sha256_hex(extracted.as_bytes())
        );
        let fetcher = MockFetcher::new()
            .ok("https://example.com/schema.json", schema)
            .ok("https://example.com/spec.html", html);
        let notice = render_with_mock(&manifest, &fetcher)?;
        assert_eq!(fetcher.requests(), 2);
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nDependency notices\n\noasis-sarif-2-1 — https://example.com/schema.json — 2.1.0-errata01-os — Section Heading\n\n{extracted}\n"
        );
        assert_eq!(notice, expected);
        assert!(notice.contains("Dependency notices"));
        assert!(!notice.contains("Applies to:"));
        assert!(!notice.contains("OASIS IPR Policy"));
        assert!(!notice.contains("RF on RAND Terms"));
        for omitted in [
            "Canonical URL:",
            "Version:",
            "SHA-256:",
            "Reference:",
            "role",
            "usage",
            "--- Notice text",
        ] {
            assert!(
                !notice.contains(omitted),
                "standard output must not contain {omitted:?}"
            );
        }
        Ok(())
    }

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_cksum();
            builder
                .append_data(&mut header, path, *body)
                .expect("append tar entry");
        }
        builder
            .into_inner()
            .expect("finish tar stream")
            .finish()
            .expect("finish gzip stream")
    }

    fn tar_gz_with_directories(directories: &[&str], entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for directory in directories {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o755);
            header.set_mtime(0);
            header.set_entry_type(tar::EntryType::Directory);
            header.set_path(directory).expect("set directory path");
            header.set_cksum();
            builder
                .append(&header, std::io::empty())
                .expect("append directory entry");
        }
        for (path, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_cksum();
            builder
                .append_data(&mut header, path, *body)
                .expect("append tar entry");
        }
        builder
            .into_inner()
            .expect("finish tar stream")
            .finish()
            .expect("finish gzip stream")
    }

    fn tar_gz_with_raw_paths(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(0);
            header.set_entry_type(tar::EntryType::Regular);
            let name = path.as_bytes();
            assert!(name.len() < 100);
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
            header.set_cksum();
            builder
                .append(&header, *body)
                .expect("append raw tar entry");
        }
        builder
            .into_inner()
            .expect("finish tar stream")
            .finish()
            .expect("finish gzip stream")
    }

    fn package_manifest(archive: &[u8], license: &[u8], path: &str, format: &str) -> String {
        format!(
            r#"schema = 1

[[sources]]
id = "packaged"
license = "MIT"
locator = {{ kind = "package", name = "example", version = "1.2.3", url = "https://example.com/example-1.2.3.tar.gz", sha256 = "{}", archive_format = "{format}" }}
documents = [
  {{ kind = "license_file", path = "{path}", sha256 = "{}" }},
]
"#,
            sha256_hex(archive),
            sha256_hex(license)
        )
    }

    #[test]
    fn package_locator_reads_packages_from_a_fetched_tar_gz_archive() -> Result<()> {
        let license = b"Package license.\n";
        let path = "example-1.2.3/LICENSE";
        let archive = tar_gz(&[(path, license)]);
        let manifest = package_manifest(&archive, license, path, "tar.gz");
        let url = "https://example.com/example-1.2.3.tar.gz";
        let fetcher = MockFetcher::new().ok(url, archive.clone());
        let notice = render_with_mock(&manifest, &fetcher)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nMIT\nApplies to:\n- example — https://example.com/example-1.2.3.tar.gz — 1.2.3\n\nPackage license.\n"
        );
        assert_eq!(notice, expected);
        for omitted in [
            "Package Archive:",
            "Package:",
            "Reference:",
            "role",
            "usage",
            "--- License text",
        ] {
            assert!(
                !notice.contains(omitted),
                "package output must not contain {omitted:?}"
            );
        }

        let directory_archive = tar_gz_with_directories(
            &["./", "example-1.2.3/", "example-1.2.3/nested/"],
            &[(path, license)],
        );
        let mut directory_reader = tar::Archive::new(GzDecoder::new(directory_archive.as_slice()));
        let directory_paths = directory_reader
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.path().unwrap().to_string_lossy().into_owned(),
                    entry.header().entry_type().is_dir(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            directory_paths,
            [
                ("./".to_owned(), true),
                ("example-1.2.3/".to_owned(), true),
                ("example-1.2.3/nested/".to_owned(), true),
                (path.to_owned(), false),
            ]
        );
        for unsafe_directory in ["../", "/tmp/", "example\\dir/", "example/../dir/"] {
            assert!(!safe_archive_directory_path(unsafe_directory));
        }
        let directory_manifest = package_manifest(&directory_archive, license, path, "tar.gz");
        let notice = render_with_mock(
            &directory_manifest,
            &MockFetcher::new().ok(url, directory_archive),
        )?;
        assert_eq!(notice, expected);

        let prefixed_archive = tar_gz_with_directories(
            &["./", "example-1.2.3/"],
            &[("./example-1.2.3/LICENSE", license)],
        );
        let prefixed_manifest = package_manifest(&prefixed_archive, license, path, "tar.gz");
        let notice = render_with_mock(
            &prefixed_manifest,
            &MockFetcher::new().ok(url, prefixed_archive),
        )?;
        assert_eq!(notice, expected);

        let missing_path = package_manifest(&archive, license, "example-1.2.3/NOTICE", "tar.gz");
        let error = render_with_mock(&missing_path, &MockFetcher::new().ok(url, archive.clone()))
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("does not contain"),
            "{error:#}"
        );

        let garbage = b"not a gzip archive";
        let bad_archive = package_manifest(garbage, license, path, "tar.gz");
        let error = render_with_mock(
            &bad_archive,
            &MockFetcher::new().ok(url, garbage.as_slice()),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("package archive"),
            "{error:#}"
        );

        let duplicate_archive = tar_gz(&[(path, license), (path, license)]);
        let duplicate_manifest = package_manifest(&duplicate_archive, license, path, "tar.gz");
        let error = render_with_mock(
            &duplicate_manifest,
            &MockFetcher::new().ok(url, duplicate_archive),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("duplicate entry"),
            "{error:#}"
        );

        let wrong_document_manifest =
            package_manifest(&archive, b"Different package license.\n", path, "tar.gz");
        let error = render_with_mock(
            &wrong_document_manifest,
            &MockFetcher::new().ok(url, archive.clone()),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("package document")
                && format!("{error:#}").contains("checksum mismatch"),
            "{error:#}"
        );

        for unsafe_path in [
            "../LICENSE",
            "/LICENSE",
            "example\\LICENSE",
            "example/./LICENSE",
            "example/../LICENSE",
        ] {
            let unsafe_archive =
                tar_gz_with_raw_paths(&[(path, license), (unsafe_path, b"escape")]);
            let unsafe_manifest = package_manifest(&unsafe_archive, license, path, "tar.gz");
            let error = render_with_mock(
                &unsafe_manifest,
                &MockFetcher::new().ok(url, unsafe_archive),
            )
            .unwrap_err();
            assert!(
                format!("{error:#}").contains("unsafe entry path"),
                "unsafe path {unsafe_path:?} was not rejected: {error:#}"
            );
        }

        let bounded_archive = tar_gz(&[("a", b"one"), ("b", b"two")]);
        let bounded_wanted = BTreeSet::from(["a", "b"]);
        let error = read_tar_gz_files_with_limits(
            &bounded_archive,
            &bounded_wanted,
            url,
            1,
            MAX_DECOMPRESSED_ARCHIVE_BYTES,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("1-entry limit"), "{error:#}");
        let error = read_tar_gz_files_with_limits(
            &bounded_archive,
            &bounded_wanted,
            url,
            MAX_ARCHIVE_ENTRIES,
            128,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("decompressed package archive exceeds"),
            "{error:#}"
        );

        let unsupported = package_manifest(&archive, license, path, "zip");
        let error = render_error(&unsupported);
        assert!(error.contains("only \"tar.gz\" is supported"), "{error}");
        Ok(())
    }

    #[test]
    fn release_notice_uses_unified_cargo_about_format_and_appends_dependency_report() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("NOTICE.txt"),
            "Upstream attribution\r\nSecond line\r\n",
        )?;
        let report = Report {
            licenses: vec![ReportLicense {
                id: "MIT".into(),
                name: "MIT License".into(),
                text: "License body".into(),
                used_by: vec![UsedBy {
                    package: Package {
                        name: "example".into(),
                        version: "1.2.3".into(),
                        source: Some(
                            "registry+https://github.com/rust-lang/crates.io-index".into(),
                        ),
                        manifest_path: directory.path().join("Cargo.toml"),
                    },
                }],
            }],
        };
        let url = test_url("LICENSE");
        let manifest = parse_manifest(&git_manifest(&[("LICENSE", TEST_LICENSE)]))?;
        let cache = Cache::new(directory.path().join("cache"));
        let fetcher = MockFetcher::new().ok(&url, TEST_LICENSE);
        let sources = collect_notice_sections(&manifest, &Downloader::new(&fetcher, &cache))?;
        let target = "aarch64-apple-darwin";
        let notice = render(&sources, Some(&report), target)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {target}\n\nMIT\nApplies to:\n- {TEST_GIT_IDENTITY}\n\nExample license\nSecond line\n\nMIT License (MIT)\nApplies to:\n- example 1.2.3\n\nLicense body\n\nThird-party source packages\n- example 1.2.3: https://crates.io/crates/example/1.2.3\n\nDependency notices\n\nexample 1.2.3 — NOTICE.txt\n\nUpstream attribution\r\nSecond line\n"
        );
        assert_eq!(notice, expected);
        assert_eq!(
            notice.matches("Third-party licenses and notices").count(),
            1
        );
        for omitted in [
            "Project Repository:",
            "Reference Revision:",
            "Branch:",
            "Role:",
            "Example usage.",
            "--- License text",
            "GENERATED",
            "DO NOT EDIT",
            "Generated by xtask",
        ] {
            assert!(
                !notice.contains(omitted),
                "release NOTICE must not contain {omitted:?}"
            );
        }
        assert!(!notice.contains(&"=".repeat(80)));
        assert!(!notice.contains(directory.path().to_str().unwrap()));
        Ok(())
    }

    #[test]
    fn manual_and_cargo_notices_share_one_terminal_dependency_notices_section() -> Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("NOTICE.txt"),
            "Cargo notice\r\nSecond line\r\n",
        )?;
        let report = Report {
            licenses: vec![ReportLicense {
                id: "MIT".into(),
                name: "MIT License".into(),
                text: "Cargo license body".into(),
                used_by: vec![UsedBy {
                    package: Package {
                        name: "example".into(),
                        version: "1.2.3".into(),
                        source: Some(
                            "registry+https://github.com/rust-lang/crates.io-index".into(),
                        ),
                        manifest_path: directory.path().join("Cargo.toml"),
                    },
                }],
            }],
        };
        let manual_license = b"Manual license text\n";
        let manual_notice = b"Manual notice text\n";
        let manifest = format!(
            r#"schema = 1

[[sources]]
id = "manual"
license = "Apache-2.0"
locator = {{ kind = "git", repository = "{TEST_REPOSITORY}", revision = "{TEST_REVISION}" }}
documents = [
  {{ kind = "notice_file", path = "NOTICE", sha256 = "{}" }},
  {{ kind = "license_file", path = "LICENSE", sha256 = "{}" }},
]
"#,
            sha256_hex(manual_notice),
            sha256_hex(manual_license)
        );
        let manifest = parse_manifest(&manifest)?;
        let cache = Cache::new(directory.path().join("cache"));
        let fetcher = MockFetcher::new()
            .ok(&test_url("NOTICE"), manual_notice)
            .ok(&test_url("LICENSE"), manual_license);
        let sources = collect_notice_sections(&manifest, &Downloader::new(&fetcher, &cache))?;
        let notice = render(&sources, Some(&report), TEST_TARGET)?;
        let expected = format!(
            "Third-party licenses and notices\nTarget: {TEST_TARGET}\n\nApache-2.0\nApplies to:\n- {TEST_GIT_IDENTITY}\n\nManual license text\n\nMIT License (MIT)\nApplies to:\n- example 1.2.3\n\nCargo license body\n\nThird-party source packages\n- example 1.2.3: https://crates.io/crates/example/1.2.3\n\nDependency notices\n\n{TEST_GIT_IDENTITY} — NOTICE\n\nManual notice text\n\nexample 1.2.3 — NOTICE.txt\n\nCargo notice\r\nSecond line\n"
        );
        assert_eq!(notice, expected);
        assert_eq!(notice.matches("Dependency notices").count(), 1);
        let source_packages = notice
            .find("Third-party source packages")
            .expect("source packages");
        let dependency_notices = notice
            .find("Dependency notices")
            .expect("dependency notices");
        let manual_notice = notice.find("Manual notice text").expect("manual notice");
        let cargo_notice = notice.find("Cargo notice").expect("cargo notice");
        assert!(source_packages < dependency_notices);
        assert!(dependency_notices < manual_notice);
        assert!(manual_notice < cargo_notice);
        Ok(())
    }
}
