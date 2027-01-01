use crate::{MAX_ARCHIVE_BYTES, sha256_file};
use dlss_core::{ReleaseId, ReleaseMetadata};
use reqwest::{
    StatusCode,
    blocking::Client,
    header::{ETAG, IF_NONE_MATCH, LINK, USER_AGENT},
};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const RELEASES_URL: &str =
    "https://api.github.com/repos/NVIDIA-RTX/Streamline/releases?per_page=100";
const OFFICIAL_DOWNLOAD_PREFIX: &str =
    "https://github.com/NVIDIA-RTX/Streamline/releases/download/";
/// How long a connection may wait: for a connection, for an API response, or
/// for the next bytes of a download.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct OfficialAsset {
    pub release: ReleaseMetadata,
    pub download_url: String,
    pub size: u64,
    pub digest: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleaseRefresh {
    NotModified,
    Modified {
        etag: Option<String>,
        assets: Vec<OfficialAsset>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum GithubError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("GitHub returned {status}{}", detail(.message))]
    Status { status: StatusCode, message: String },
    #[error("download exceeds safety limit")]
    TooLarge,
    #[error("download digest mismatch")]
    DigestMismatch,
    #[error("download size mismatch: expected {expected} bytes, received {actual} bytes")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("download stopped after {received} bytes: {reason}")]
    Interrupted { received: u64, reason: String },
    #[error("GitHub listed {asset} in {release} with a malformed SHA-256 digest: {digest}")]
    InvalidDigest {
        release: String,
        asset: String,
        digest: String,
    },
    #[error("too many GitHub release pages")]
    TooManyPages,
    #[error("release asset URL is outside the official NVIDIA-RTX/Streamline download path")]
    UnexpectedDownloadUrl,
}

pub struct GithubCatalogClient {
    client: Client,
    releases_url: String,
    enforce_official_downloads: bool,
    timeout: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DownloadProgress {
    pub received: u64,
    pub total: Option<u64>,
}

impl GithubCatalogClient {
    /// Creates the constrained official-release HTTP client.
    ///
    /// # Errors
    /// Returns an error when the HTTP client cannot be constructed.
    pub fn new() -> Result<Self, GithubError> {
        Self::with_timeout(NETWORK_TIMEOUT)
    }

    fn with_timeout(timeout: Duration) -> Result<Self, GithubError> {
        // `reqwest/rustls-no-provider` leaves provider selection to the
        // application. Installing ring is idempotent; an error only means a
        // provider was already installed by another client in this process.
        #[expect(
            deprecated,
            reason = "app-update installs ring too, and explains why it keeps it"
        )]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
        Ok(Self {
            // The blocking client applies this timeout to each wait on its own:
            // once for the response headers, then to every read of the body.
            // A download that keeps receiving data can take as long as it
            // needs, and one that stops sending fails after `timeout`. API
            // requests also get a total deadline in `refresh`.
            client: Client::builder()
                .timeout(timeout)
                .connect_timeout(timeout)
                .build()?,
            releases_url: RELEASES_URL.into(),
            enforce_official_downloads: true,
            timeout,
        })
    }

    #[cfg(test)]
    fn with_releases_url(releases_url: String) -> Result<Self, GithubError> {
        Self::for_test(releases_url, NETWORK_TIMEOUT)
    }

    #[cfg(test)]
    fn for_test(releases_url: String, timeout: Duration) -> Result<Self, GithubError> {
        let mut client = Self::with_timeout(timeout)?;
        client.releases_url = releases_url;
        client.enforce_official_downloads = false;
        Ok(client)
    }

    /// Refreshes all pages of official release metadata.
    ///
    /// # Errors
    /// Returns an error for transport, status, decoding, or pagination failures.
    pub fn refresh(&self, previous_etag: Option<&str>) -> Result<ReleaseRefresh, GithubError> {
        tracing::info!(etag = previous_etag, "refreshing GitHub release catalog");
        let mut url = Some(self.releases_url.clone());
        let mut assets = Vec::new();
        let mut etag = None;
        let mut page = 0;
        while let Some(current) = url.take() {
            page += 1;
            if page > 20 {
                return Err(GithubError::TooManyPages);
            }
            // A total deadline: a release page is small, so a response that
            // takes longer than this is stuck, not slow.
            let mut request = self
                .client
                .get(&current)
                .header(USER_AGENT, "dlss-updater")
                .timeout(self.timeout);
            if page == 1
                && let Some(previous_etag) = previous_etag
            {
                request = request.header(IF_NONE_MATCH, previous_etag);
            }
            let response = request.send()?;
            if page == 1 && response.status() == StatusCode::NOT_MODIFIED {
                return Ok(ReleaseRefresh::NotModified);
            }
            if !response.status().is_success() {
                return Err(status_error(response));
            }
            if page == 1 {
                etag = response
                    .headers()
                    .get(ETAG)
                    .and_then(|value| value.to_str().ok())
                    .map(ToOwned::to_owned);
            }
            url = response
                .headers()
                .get(LINK)
                .and_then(|value| value.to_str().ok())
                .and_then(next_link);
            let releases: Vec<ApiRelease> = response.json()?;
            assets.extend(select_assets(releases));
        }
        assets.sort_by(|left, right| {
            (right.release.published_unix, &right.release.tag)
                .cmp(&(left.release.published_unix, &left.release.tag))
        });
        tracing::info!(releases = assets.len(), "GitHub release catalog refreshed");
        Ok(ReleaseRefresh::Modified { etag, assets })
    }

    /// Downloads and validates one official archive while reporting progress.
    ///
    /// # Errors
    /// Returns an error for transport, size, digest, or persistence failures.
    pub fn download_with_progress(
        &self,
        asset: &OfficialAsset,
        destination: &Path,
        mut progress: impl FnMut(DownloadProgress),
    ) -> Result<PathBuf, GithubError> {
        if self.enforce_official_downloads
            && !asset.download_url.starts_with(OFFICIAL_DOWNLOAD_PREFIX)
        {
            return Err(GithubError::UnexpectedDownloadUrl);
        }
        if asset.size > MAX_ARCHIVE_BYTES {
            return Err(GithubError::TooLarge);
        }
        tracing::info!(release = %asset.release.tag, bytes = asset.size, "downloading release archive");
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = destination.with_extension("zip.partial");
        let mut response = self
            .client
            .get(&asset.download_url)
            .header(USER_AGENT, "dlss-updater")
            .send()?;
        if !response.status().is_success() {
            return Err(status_error(response));
        }
        let response_size = response.content_length();
        if let (Some(actual), true) = (response_size, asset.size > 0)
            && actual != asset.size
        {
            return Err(GithubError::SizeMismatch {
                expected: asset.size,
                actual,
            });
        }
        let total = response_size.or((asset.size > 0).then_some(asset.size));
        if total.is_some_and(|size| size > MAX_ARCHIVE_BYTES) {
            return Err(GithubError::TooLarge);
        }
        progress(DownloadProgress { received: 0, total });
        let result = (|| {
            let mut output = File::create(&temporary)?;
            let mut received = 0_u64;
            let mut buffer = vec![0_u8; 64 * 1024];
            loop {
                let read = match response.read(&mut buffer) {
                    Ok(read) => read,
                    Err(error) => {
                        return Err(GithubError::Interrupted {
                            received,
                            reason: read_failure(&error, self.timeout),
                        });
                    }
                };
                if read == 0 {
                    break;
                }
                received += read as u64;
                if received > MAX_ARCHIVE_BYTES {
                    return Err(GithubError::TooLarge);
                }
                output.write_all(&buffer[..read])?;
                progress(DownloadProgress { received, total });
            }
            output.flush()?;
            output.sync_all()?;
            if let Some(expected) = total
                && received != expected
            {
                return Err(GithubError::SizeMismatch {
                    expected,
                    actual: received,
                });
            }
            if let Some(expected) = asset.digest
                && sha256_file(&temporary)? != expected
            {
                return Err(GithubError::DigestMismatch);
            }
            fs::rename(&temporary, destination)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        tracing::info!(release = %asset.release.tag, path = %destination.display(), "release archive downloaded");
        Ok(destination.to_owned())
    }
}

/// Why reading a download failed, in words: a stall names the timeout, and
/// any other error lists its causes.
///
/// reqwest reports a timed-out read as "error decoding response body", which
/// hides the cause, so a timeout is found by walking the error's causes.
fn read_failure(error: &std::io::Error, timeout: Duration) -> String {
    let timed_out = error.kind() == std::io::ErrorKind::TimedOut
        || error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout);
    if timed_out {
        let seconds = timeout.as_secs();
        return format!(
            "no data arrived for {seconds} second{}",
            if seconds == 1 { "" } else { "s" }
        );
    }
    let mut parts = vec![error.to_string()];
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !parts.iter().any(|part| part.contains(&text)) {
            parts.push(text);
        }
        source = cause.source();
    }
    parts.join(": ")
}

/// Revalidates a cached archive against its release metadata.
///
/// # Errors
/// Returns an error when the file is missing, oversized, truncated, or has a
/// different digest.
pub fn validate_cached_archive(asset: &OfficialAsset, path: &Path) -> Result<(), GithubError> {
    let actual = path.metadata()?.len();
    if actual > MAX_ARCHIVE_BYTES {
        return Err(GithubError::TooLarge);
    }
    if asset.size > 0 && actual != asset.size {
        return Err(GithubError::SizeMismatch {
            expected: asset.size,
            actual,
        });
    }
    if let Some(expected) = asset.digest
        && sha256_file(path)? != expected
    {
        return Err(GithubError::DigestMismatch);
    }
    Ok(())
}

/// The error for a request GitHub refused. The API explains a refusal in a
/// JSON `message`. Any other body, such as the HTML page GitHub serves during
/// an outage, is left out, because the error is shown to the user.
fn status_error(response: reqwest::blocking::Response) -> GithubError {
    let status = response.status();
    let message = response
        .json::<ApiError>()
        .map_or_default(|error| error.message.chars().take(200).collect());
    GithubError::Status { status, message }
}

/// The `: <message>` suffix of a status error, or nothing without a message.
fn detail(message: &str) -> String {
    if message.is_empty() {
        String::new()
    } else {
        format!(": {message}")
    }
}

#[derive(Deserialize)]
struct ApiError {
    message: String,
}

#[derive(Clone, Deserialize)]
struct ApiRelease {
    tag_name: String,
    published_at: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<ApiAsset>,
}

#[derive(Clone, Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

/// Picks each release's x86-64 desktop archive. A release whose archive
/// carries a malformed digest is left out, so it can never download without
/// the check GitHub offered, while every other release stays usable.
fn select_assets(releases: Vec<ApiRelease>) -> Vec<OfficialAsset> {
    releases
        .into_iter()
        .filter_map(|release| {
            select_asset(release)
                .inspect_err(|error| {
                    tracing::warn!(%error, "leaving a release with a malformed digest out of the catalog");
                })
                .ok()
                .flatten()
        })
        .collect()
}

/// Picks the x86-64 desktop archive out of one release.
///
/// Since v2.14.1 a release also carries `-aarch64` and `-arm64ec` archives,
/// and the GitHub API lists them before the x86-64 one. Their DLLs live under
/// `bin/arm64`, so extraction finds no `bin/x64` candidate and the release
/// fails to prepare. Match the exact `streamline-sdk-<tag>.zip` name, which no
/// architecture-suffixed archive can satisfy. If NVIDIA ever renames the
/// x86-64 archive, the release disappears from the catalog instead of
/// downloading the wrong architecture.
///
/// # Errors
/// Returns an error when the archive's digest is present but malformed.
fn select_asset(release: ApiRelease) -> Result<Option<OfficialAsset>, GithubError> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let wanted = format!(
        "streamline-sdk-{}.zip",
        release.tag_name.to_ascii_lowercase()
    );
    let Some(asset) = release
        .assets
        .into_iter()
        .find(|asset| asset.name.to_ascii_lowercase() == wanted)
    else {
        return Ok(None);
    };
    let digest = match asset.digest.as_deref() {
        None | Some("") => None,
        Some(value) => Some(
            parse_digest(value).ok_or_else(|| GithubError::InvalidDigest {
                release: release.tag_name.clone(),
                asset: asset.name.clone(),
                digest: value.to_owned(),
            })?,
        ),
    };
    Ok(Some(OfficialAsset {
        release: ReleaseMetadata {
            id: ReleaseId(release.tag_name.clone()),
            tag: release.tag_name,
            asset_name: asset.name,
            published_unix: release
                .published_at
                .parse::<jiff::Timestamp>()
                .map_or_default(jiff::Timestamp::as_second),
        },
        download_url: asset.browser_download_url,
        size: asset.size,
        digest,
    }))
}

/// Parses GitHub's `sha256:<64 hex digits>` asset digest.
fn parse_digest(value: &str) -> Option<[u8; 32]> {
    dlss_core::parse_sha256_hex(value.strip_prefix("sha256:")?)
}

fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let mut pieces = part.trim().split(';');
        let url = pieces.next()?.trim();
        let relation = pieces.any(|piece| piece.trim() == r#"rel="next""#);
        if relation {
            url.strip_prefix('<')
                .and_then(|url| url.strip_suffix('>'))
                .map(ToOwned::to_owned)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };
    use tempfile::tempdir;

    fn mock_server(
        build_responses: impl FnOnce(&str) -> Vec<Vec<u8>>,
    ) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let responses = build_responses(&base);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let handle = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                loop {
                    let count = stream.read(&mut buffer).unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).into_owned());
                stream.write_all(&response).unwrap();
            }
        });
        (base, requests, handle)
    }

    fn response(status: &str, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
        let mut bytes = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        )
        .into_bytes();
        for (name, value) in headers {
            bytes.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn parses_only_sha256_digests() {
        let text = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(parse_digest(&text), Some([0xab; 32]));
        assert_eq!(parse_digest("sha512:abcd"), None);
        assert_eq!(parse_digest("sha256:not-hex"), None);
    }

    #[test]
    fn a_malformed_digest_fails_and_a_missing_one_stays_absent() {
        let with_digest = |digest: Option<String>| {
            let mut release = arch_release(&[("streamline-sdk-v2.14.1.zip", "x64")]);
            release.assets[0].digest = digest;
            select_asset(release)
        };
        let valid = format!("sha256:{}", "ab".repeat(32));
        assert_eq!(
            with_digest(Some(valid)).unwrap().unwrap().digest,
            Some([0xab; 32])
        );
        assert_eq!(with_digest(None).unwrap().unwrap().digest, None);
        assert_eq!(
            with_digest(Some(String::new())).unwrap().unwrap().digest,
            None
        );
        for malformed in [
            "sha256:not-hex".to_owned(),
            format!("sha256:{}", "+f".repeat(32)),
            format!("sha512:{}", "ab".repeat(32)),
            // 64 bytes, but a two-byte character straddles a digit pair.
            format!("sha256:a{}", "é".repeat(31)),
        ] {
            assert!(
                matches!(
                    with_digest(Some(malformed.clone())),
                    Err(GithubError::InvalidDigest { .. })
                ),
                "{malformed}"
            );
        }
    }

    #[test]
    fn a_refused_request_reports_only_github_api_messages() {
        let (base, _, server) = mock_server(|_| {
            vec![
                response(
                    "504 Gateway Timeout",
                    &[],
                    b"<!DOCTYPE html>\n<html><head><title>Unicorn!</title></head></html>",
                ),
                response(
                    "403 Forbidden",
                    &[],
                    br#"{"message":"API rate limit exceeded"}"#,
                ),
            ]
        });
        let client = GithubCatalogClient::with_releases_url(format!("{base}/releases")).unwrap();
        assert_eq!(
            client.refresh(None).unwrap_err().to_string(),
            "GitHub returned 504 Gateway Timeout"
        );
        assert_eq!(
            client.refresh(None).unwrap_err().to_string(),
            "GitHub returned 403 Forbidden: API rate limit exceeded"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_malformed_digest_drops_only_its_own_release() {
        let mut bad = arch_release(&[("streamline-sdk-v2.14.1.zip", "bad")]);
        bad.assets[0].digest = Some("sha256:not-hex".into());
        let mut good = arch_release(&[("streamline-sdk-v2.14.0.zip", "good")]);
        good.tag_name = "v2.14.0".into();
        let urls: Vec<_> = select_assets(vec![bad, good])
            .into_iter()
            .map(|asset| asset.download_url)
            .collect();
        assert_eq!(urls, ["good"]);
    }

    #[test]
    fn follows_only_next_pagination_link() {
        let header =
            r#"<https://api.example/page/1>; rel="prev", <https://api.example/page/3>; rel="next""#;
        assert_eq!(
            next_link(header).as_deref(),
            Some("https://api.example/page/3")
        );
    }

    #[test]
    fn filters_drafts_prereleases_and_unrelated_assets() {
        let release = ApiRelease {
            tag_name: "v2.12.0".into(),
            published_at: "2026-01-02T03:04:05Z".into(),
            draft: false,
            prerelease: false,
            assets: vec![
                ApiAsset {
                    name: "source.zip".into(),
                    browser_download_url: "bad".into(),
                    size: 1,
                    digest: None,
                },
                ApiAsset {
                    name: "streamline-sdk-v2.12.0.zip".into(),
                    browser_download_url: "good".into(),
                    size: 2,
                    digest: None,
                },
            ],
        };
        assert_eq!(
            select_asset(release.clone()).unwrap().unwrap().download_url,
            "good"
        );
        // The same release, eligible asset and all, is skipped as a draft or
        // a prerelease.
        let draft = ApiRelease {
            draft: true,
            ..release.clone()
        };
        assert!(select_asset(draft).unwrap().is_none());
        let prerelease = ApiRelease {
            prerelease: true,
            ..release
        };
        assert!(select_asset(prerelease).unwrap().is_none());
    }

    fn arch_release(assets: &[(&str, &str)]) -> ApiRelease {
        ApiRelease {
            tag_name: "v2.14.1".into(),
            published_at: "2026-09-08T15:29:48Z".into(),
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|(name, url)| ApiAsset {
                    name: (*name).into(),
                    browser_download_url: (*url).into(),
                    size: 1,
                    digest: None,
                })
                .collect(),
        }
    }

    #[test]
    fn skips_arm_archives_listed_before_the_x86_64_one() {
        let release = arch_release(&[
            ("streamline-sdk-v2.14.1-aarch64.zip", "arm"),
            ("streamline-sdk-v2.14.1-arm64ec.zip", "armec"),
            ("streamline-sdk-v2.14.1.zip", "x64"),
        ]);
        let selected = select_asset(release).unwrap().unwrap();
        assert_eq!(selected.download_url, "x64");
        assert_eq!(selected.release.asset_name, "streamline-sdk-v2.14.1.zip");
    }

    #[test]
    fn rejects_a_release_without_an_x86_64_archive() {
        let release = arch_release(&[
            ("streamline-sdk-v2.14.1-aarch64.zip", "arm"),
            ("streamline-sdk-v2.14.1-arm64ec.zip", "armec"),
        ]);
        assert!(select_asset(release).unwrap().is_none());
    }

    #[test]
    fn refresh_uses_etag_pagination_and_explicit_latest_ordering() {
        let (base, requests, server) = mock_server(|base| {
            let page_one = format!(
                r#"[{{"tag_name":"v1","published_at":"2025-01-01T00:00:00Z","draft":false,"prerelease":false,"assets":[{{"name":"streamline-sdk-v1.zip","browser_download_url":"{base}/v1.zip","size":1,"digest":null}}]}}]"#
            );
            let page_two = format!(
                r#"[{{"tag_name":"v2","published_at":"2026-01-01T00:00:00Z","draft":false,"prerelease":false,"assets":[{{"name":"streamline-sdk-v2.zip","browser_download_url":"{base}/v2.zip","size":2,"digest":null}}]}}]"#
            );
            vec![
                response(
                    "200 OK",
                    &[
                        ("ETag", "\"current\"".into()),
                        ("Link", format!("<{base}/page/2>; rel=\"next\"")),
                    ],
                    page_one.as_bytes(),
                ),
                response("200 OK", &[], page_two.as_bytes()),
            ]
        });
        let client = GithubCatalogClient::with_releases_url(format!("{base}/page/1")).unwrap();
        let ReleaseRefresh::Modified { assets, etag } =
            client.refresh(Some("\"previous\"")).unwrap()
        else {
            panic!("expected a modified catalog");
        };
        server.join().unwrap();
        assert_eq!(etag.as_deref(), Some("\"current\""));
        assert_eq!(assets[0].release.tag, "v2");
        let requests = requests.lock().unwrap();
        assert!(requests[0].contains("if-none-match: \"previous\""));
        assert!(!requests[1].contains("if-none-match"));
    }

    #[test]
    fn refresh_honors_not_modified() {
        let (base, _, server) = mock_server(|_| vec![response("304 Not Modified", &[], b"")]);
        let client = GithubCatalogClient::with_releases_url(base).unwrap();
        assert_eq!(
            client.refresh(Some("\"current\"")).unwrap(),
            ReleaseRefresh::NotModified
        );
        server.join().unwrap();
    }

    #[test]
    fn download_enforces_digest_size_and_reports_progress() {
        let body = b"validated archive bytes";
        let expected: [u8; 32] = Sha256::digest(body).into();
        let (base, _, server) = mock_server(|_| vec![response("200 OK", &[], body)]);
        let asset = OfficialAsset {
            release: ReleaseMetadata {
                id: ReleaseId("v1".into()),
                tag: "v1".into(),
                asset_name: "streamline-sdk-v1.zip".into(),
                published_unix: 1,
            },
            download_url: base,
            size: body.len() as u64,
            digest: Some(expected),
        };
        let directory = tempdir().unwrap();
        let destination = directory.path().join("archive.zip");
        let mut updates = Vec::new();
        GithubCatalogClient::with_releases_url("test".into())
            .unwrap()
            .download_with_progress(&asset, &destination, |progress| updates.push(progress))
            .unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(destination).unwrap(), body);
        assert_eq!(updates.last().unwrap().received, body.len() as u64);

        let too_large = OfficialAsset {
            size: MAX_ARCHIVE_BYTES + 1,
            ..asset.clone()
        };
        assert!(matches!(
            GithubCatalogClient::with_releases_url("test".into())
                .unwrap()
                .download_with_progress(
                    &too_large,
                    &directory.path().join("too-large.zip"),
                    |_| {}
                ),
            Err(GithubError::TooLarge)
        ));

        let (base, _, server) = mock_server(|_| vec![response("200 OK", &[], body)]);
        let wrong_digest = OfficialAsset {
            download_url: base,
            digest: Some([0; 32]),
            ..asset
        };
        assert!(matches!(
            GithubCatalogClient::with_releases_url("test".into())
                .unwrap()
                .download_with_progress(&wrong_digest, &directory.path().join("wrong.zip"), |_| {}),
            Err(GithubError::DigestMismatch)
        ));
        server.join().unwrap();
    }

    #[test]
    fn download_rejects_metadata_and_response_size_disagreement() {
        let body = b"short";
        let (base, _, server) = mock_server(|_| vec![response("200 OK", &[], body)]);
        let asset = OfficialAsset {
            release: ReleaseMetadata {
                id: ReleaseId("v1".into()),
                tag: "v1".into(),
                asset_name: "streamline-sdk-v1.zip".into(),
                published_unix: 1,
            },
            download_url: base,
            size: body.len() as u64 + 1,
            digest: None,
        };
        let directory = tempdir().unwrap();
        let error = GithubCatalogClient::with_releases_url("test".into())
            .unwrap()
            .download_with_progress(&asset, &directory.path().join("archive.zip"), |_| {})
            .unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, GithubError::SizeMismatch { .. }));
    }

    /// Serves one download: the headers for a `length`-byte body, then each
    /// chunk after its delay, then holds the connection open for `hold`.
    fn paced_server(
        length: usize,
        chunks: Vec<(Duration, &'static [u8])>,
        hold: Duration,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n").as_bytes(),
                )
                .unwrap();
            for (delay, chunk) in chunks {
                thread::sleep(delay);
                // The client may have given up already.
                if stream
                    .write_all(chunk)
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    return;
                }
            }
            thread::sleep(hold);
        });
        (base, handle)
    }

    fn paced_asset(url: String, size: usize) -> OfficialAsset {
        OfficialAsset {
            release: ReleaseMetadata {
                id: ReleaseId("v1".into()),
                tag: "v1".into(),
                asset_name: "streamline-sdk-v1.zip".into(),
                published_unix: 1,
            },
            download_url: url,
            size: size as u64,
            digest: None,
        }
    }

    #[test]
    fn a_stalled_download_fails_with_the_timeout_not_a_size_mismatch() {
        let timeout = Duration::from_secs(1);
        let (base, server) =
            paced_server(10, vec![(Duration::ZERO, b"abc")], Duration::from_secs(4));
        let directory = tempdir().unwrap();
        let started = std::time::Instant::now();
        let error = GithubCatalogClient::for_test("test".into(), timeout)
            .unwrap()
            .download_with_progress(
                &paced_asset(base, 10),
                &directory.path().join("a.zip"),
                |_| {},
            )
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(
            matches!(&error, GithubError::Interrupted { received: 3, reason }
                if reason.contains("no data arrived for 1 second")),
            "{error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_slow_steady_download_outlasts_the_timeout() {
        let timeout = Duration::from_secs(1);
        let pause = Duration::from_millis(400);
        let chunk: &'static [u8] = b"0123456789";
        // Six pauses take 2.4 seconds in total, but no single wait reaches
        // the timeout.
        let (base, server) = paced_server(60, vec![(pause, chunk); 6], Duration::ZERO);
        let directory = tempdir().unwrap();
        let destination = directory.path().join("slow.zip");
        GithubCatalogClient::for_test("test".into(), timeout)
            .unwrap()
            .download_with_progress(&paced_asset(base, 60), &destination, |_| {})
            .unwrap();
        assert_eq!(fs::read(destination).unwrap(), chunk.repeat(6));
        server.join().unwrap();
    }

    #[test]
    fn a_release_list_that_never_answers_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(4));
            drop(stream);
        });
        let started = std::time::Instant::now();
        let client = GithubCatalogClient::for_test(base, Duration::from_secs(1)).unwrap();
        assert!(client.refresh(None).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        server.join().unwrap();
    }

    #[test]
    fn cached_archive_revalidates_size_and_digest() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("archive.zip");
        fs::write(&path, b"valid").unwrap();
        let asset = OfficialAsset {
            release: ReleaseMetadata {
                id: ReleaseId("v1".into()),
                tag: "v1".into(),
                asset_name: "streamline-sdk-v1.zip".into(),
                published_unix: 1,
            },
            download_url: String::new(),
            size: 5,
            digest: Some(Sha256::digest(b"valid").into()),
        };
        validate_cached_archive(&asset, &path).unwrap();
        fs::write(&path, b"tampr").unwrap();
        assert!(matches!(
            validate_cached_archive(&asset, &path),
            Err(GithubError::DigestMismatch)
        ));
        fs::write(&path, b"shorter").unwrap();
        assert!(matches!(
            validate_cached_archive(&asset, &path),
            Err(GithubError::SizeMismatch { .. })
        ));
    }

    #[test]
    fn production_client_rejects_non_official_download_urls() {
        let asset = OfficialAsset {
            release: ReleaseMetadata {
                id: ReleaseId("v1".into()),
                tag: "v1".into(),
                asset_name: "streamline-sdk-v1.zip".into(),
                published_unix: 1,
            },
            download_url: "https://example.invalid/streamline.zip".into(),
            size: 1,
            digest: None,
        };
        let directory = tempdir().unwrap();
        assert!(matches!(
            GithubCatalogClient::new().unwrap().download_with_progress(
                &asset,
                &directory.path().join("archive.zip"),
                |_| {}
            ),
            Err(GithubError::UnexpectedDownloadUrl)
        ));
    }
}
