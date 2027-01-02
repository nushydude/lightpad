//! Native Windows update checker and self-updater matching the LightFrame release channel pattern.
//!
//! Fetches `latest.json` over HTTPS via WinHTTP (using the system proxy and Windows TLS trust store),
//! compares semantic versions across Stable and optional Preview channels, verifies SHA-256 via
//! Windows CNG (`BCrypt`), atomically swaps the executable, and relaunches.

mod changelog;
mod http;

use std::{cmp::Ordering, fs, io::Write, path::PathBuf, process::Command, thread, time::Duration};

use changelog::{NO_RELEASE_NOTES, compare_web_url};
use http::{Sha256Hasher, UrlPolicy, http_get, http_stream_with_accept};

pub use changelog::{enrich_update_changelog, format_markdown_notes};
#[cfg(test)]
pub use http::sha256_hex;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const STABLE_UPDATE_ENDPOINT: &str =
    "https://github.com/nushydude/lightpad/releases/latest/download/latest.json";
const PREVIEW_UPDATE_ENDPOINT: &str =
    "https://github.com/nushydude/lightpad/releases/download/app-preview-channel/latest.json";
pub const INITIAL_CHECK_DELAY_MS: u64 = 8_000;

const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_BINARY_BYTES: usize = 64 * 1024 * 1024;
const OLD_CLEANUP_ATTEMPTS: usize = 20;
const OLD_CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Preview,
}

impl UpdateChannel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Preview => "Preview",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub notes: String,
    pub changelog: String,
    pub compare_url: String,
    pub url: String,
    pub sha256: String,
    pub channel: UpdateChannel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Text(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Num(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Num(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub(super) fn trim_version_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.strip_prefix('v').unwrap_or(trimmed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreIdent>,
}

fn is_valid_semver_ident(ident: &str) -> bool {
    !ident.is_empty()
        && ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn parse_semver_core_part(part: &str, raw: &str) -> Result<u64, String> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid version '{raw}'"));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(format!("Invalid leading zero in version '{raw}'"));
    }
    part.parse::<u64>()
        .map_err(|_| format!("Invalid version '{raw}'"))
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = trim_version_prefix(raw);
        let (without_build, build_part) = match trimmed.split_once('+') {
            Some((rest, build)) => (rest, Some(build)),
            None => (trimmed, None),
        };
        if let Some(build_str) = build_part {
            if build_str.is_empty() || !build_str.split('.').all(is_valid_semver_ident) {
                return Err(format!("Invalid build metadata in '{raw}'"));
            }
        }
        let (core, pre_part) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts
            .next()
            .ok_or_else(|| format!("Invalid version '{raw}'"))
            .and_then(|p| parse_semver_core_part(p, raw))?;
        let minor = parts
            .next()
            .ok_or_else(|| format!("Invalid version '{raw}'"))
            .and_then(|p| parse_semver_core_part(p, raw))?;
        let patch = parts
            .next()
            .ok_or_else(|| format!("Invalid version '{raw}'"))
            .and_then(|p| parse_semver_core_part(p, raw))?;
        if parts.next().is_some() {
            return Err(format!("Invalid version '{raw}'"));
        }
        let mut pre = Vec::new();
        if let Some(pre_str) = pre_part {
            if pre_str.is_empty() {
                return Err(format!("Invalid prerelease in '{raw}'"));
            }
            for ident in pre_str.split('.') {
                if !is_valid_semver_ident(ident) {
                    return Err(format!("Invalid prerelease in '{raw}'"));
                }
                if ident.bytes().all(|b| b.is_ascii_digit()) {
                    if ident.len() > 1 && ident.starts_with('0') {
                        return Err(format!("Invalid prerelease leading zero in '{raw}'"));
                    }
                    let num = ident
                        .parse::<u64>()
                        .map_err(|_| format!("Invalid prerelease number in '{raw}'"))?;
                    pre.push(PreIdent::Num(num));
                } else {
                    pre.push(PreIdent::Text(ident.to_owned()));
                }
            }
        }
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    pub fn cmp_precedence(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

fn select_newest_update<T>(
    current_version: &str,
    candidates: impl IntoIterator<Item = (String, T)>,
) -> Result<Option<T>, String> {
    let current = SemVer::parse(current_version)?;
    let mut newest: Option<(SemVer, T)> = None;
    for (version_str, candidate) in candidates {
        let version = SemVer::parse(&version_str)?;
        if version.cmp_precedence(&current) != Ordering::Greater {
            continue;
        }
        let is_newer = newest
            .as_ref()
            .is_none_or(|(best, _)| version.cmp_precedence(best) == Ordering::Greater);
        if is_newer {
            newest = Some((version, candidate));
        }
    }
    Ok(newest.map(|(_, candidate)| candidate))
}

fn combine_preview_candidates<T>(
    current_version: &str,
    stable: Result<Option<(String, T)>, String>,
    preview: Result<Option<(String, T)>, String>,
) -> Result<Option<T>, String> {
    let (stable, stable_err) = match stable {
        Ok(v) => (v, None),
        Err(e) => (None, Some(format!("stable feed: {e}"))),
    };
    let (preview, preview_err) = match preview {
        Ok(v) => (v, None),
        Err(e) => (None, Some(format!("preview feed: {e}"))),
    };
    let errors: Vec<_> = [stable_err, preview_err].into_iter().flatten().collect();
    if errors.len() == 2 {
        return Err(format!(
            "Failed to check stable and preview feeds: {}",
            errors.join("; ")
        ));
    }
    select_newest_update(current_version, [stable, preview].into_iter().flatten())
}

fn parse_https_authority_and_path(url: &str) -> Result<(&str, &str), String> {
    if url.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\') {
        return Err("Update URL contains invalid characters".to_owned());
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "Update URL must use HTTPS".to_owned())?;
    if !scheme.eq_ignore_ascii_case("https") {
        return Err("Update URL must use HTTPS".to_owned());
    }
    let (authority, path_and_more) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("Untrusted update download host: {authority}"));
    }
    let path = path_and_more
        .split(['?', '#'])
        .next()
        .unwrap_or(path_and_more);
    Ok((authority, path))
}

fn normalize_https_host(authority: &str) -> Result<String, String> {
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    if host.is_empty() || host.contains('@') || host.contains(':') {
        return Err(format!("Untrusted update download host: {authority}"));
    }
    Ok(host.to_ascii_lowercase())
}

pub(super) fn validate_https_url(url: &str) -> Result<(), String> {
    let (authority, _) = parse_https_authority_and_path(url)?;
    let port_str = if authority.starts_with('[') {
        let (_, after_bracket) = authority
            .split_once(']')
            .ok_or_else(|| format!("Invalid update host: {authority}"))?;
        if after_bracket.is_empty() {
            None
        } else if let Some(port) = after_bracket.strip_prefix(':') {
            Some(port)
        } else {
            return Err(format!("Invalid update host: {authority}"));
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("Invalid update host: {authority}"));
        }
        Some(port)
    } else {
        None
    };
    if let Some(port) = port_str {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid update host: {authority}"));
        }
        let parsed_port = port
            .parse::<u16>()
            .map_err(|_| format!("Invalid update port in host: {authority}"))?;
        if parsed_port == 0 {
            return Err(format!("Invalid update port in host: {authority}"));
        }
    }
    Ok(())
}

pub(super) fn validate_download_url(url: &str) -> Result<(), String> {
    let (authority, raw_path) = parse_https_authority_and_path(url)?;
    let path = raw_path
        .strip_prefix('/')
        .ok_or_else(|| "Update URL is missing path".to_owned())?;
    let host_lower = normalize_https_host(authority)?;
    let has_traversal = path.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        seg == "."
            || seg == ".."
            || lower.contains("%2e")
            || lower.contains("%2f")
            || lower.contains("%5c")
    });
    if has_traversal {
        return Err("Update URL contains invalid path segments".to_owned());
    }
    let allowed = if host_lower == "github.com" {
        let mut segs = path.split('/');
        matches!(
            (segs.next(), segs.next(), segs.next(), segs.next()),
            (Some("nushydude"), Some("lightpad"), Some("releases"), Some(next)) if !next.is_empty()
        )
    } else {
        host_lower == "objects.githubusercontent.com"
            || host_lower == "release-assets.githubusercontent.com"
    };
    if !allowed {
        return Err(format!("Untrusted update download host: {authority}"));
    }
    Ok(())
}

fn parse_manifest(bytes: &[u8], channel: UpdateChannel) -> Result<UpdateInfo, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid update manifest: {e}"))?;
    let required_str = |key: &str, err: &str| -> Result<&str, String> {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| err.to_owned())
    };
    let version = trim_version_prefix(required_str(
        "version",
        "Update manifest is missing version",
    )?)
    .to_owned();
    SemVer::parse(&version)?;
    let url = required_str("url", "Update manifest is missing download URL")?.to_owned();
    validate_download_url(&url)?;
    let sha256 = required_str(
        "sha256",
        "Update manifest is missing valid SHA-256 checksum",
    )
    .map(str::to_ascii_lowercase)
    .ok()
    .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    .ok_or_else(|| "Update manifest is missing valid SHA-256 checksum".to_owned())?;
    let notes = value
        .get("notes")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let changelog = {
        let formatted = format_markdown_notes(&notes);
        if formatted.is_empty() {
            NO_RELEASE_NOTES.to_owned()
        } else {
            formatted
        }
    };
    let compare_url = compare_web_url(CURRENT_VERSION, &version);
    Ok(UpdateInfo {
        version,
        notes,
        changelog,
        compare_url,
        url,
        sha256,
        channel,
    })
}

fn fetch_manifest(
    endpoint: &str,
    channel: UpdateChannel,
) -> Result<Option<(String, UpdateInfo)>, String> {
    let bytes = http_get(endpoint, MAX_MANIFEST_BYTES)?;
    let info = parse_manifest(&bytes, channel)?;
    Ok(Some((info.version.clone(), info)))
}

pub fn check_for_update(channel: UpdateChannel) -> Result<Option<UpdateInfo>, String> {
    match channel {
        UpdateChannel::Stable => {
            let stable = fetch_manifest(STABLE_UPDATE_ENDPOINT, UpdateChannel::Stable)?;
            select_newest_update(CURRENT_VERSION, stable)
        }
        UpdateChannel::Preview => {
            let preview_handle =
                thread::spawn(|| fetch_manifest(PREVIEW_UPDATE_ENDPOINT, UpdateChannel::Preview));
            let stable = fetch_manifest(STABLE_UPDATE_ENDPOINT, UpdateChannel::Stable);
            let preview = preview_handle
                .join()
                .unwrap_or_else(|_| Err("Preview feed thread panicked".into()));
            combine_preview_candidates(CURRENT_VERSION, stable, preview)
        }
    }
}

fn stream_verified_to_file(
    staged: &std::path::Path,
    expected_sha256: &str,
    stream: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String>,
) -> Result<(), String> {
    let stage_result = (|| -> Result<(), String> {
        let parent_display = staged
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_owned());
        let mut file = fs::File::create(staged)
            .map_err(|e| format!("Couldn't stage update file in {parent_display}: {e}"))?;
        let mut hasher = Sha256Hasher::new()?;
        let mut write_and_hash = |chunk: &[u8]| -> Result<(), String> {
            file.write_all(chunk)
                .map_err(|e| format!("Couldn't write staged update: {e}"))?;
            hasher.update(chunk)
        };
        stream(&mut write_and_hash)?;
        file.sync_all()
            .map_err(|e| format!("Couldn't flush staged update: {e}"))?;
        drop(file);
        let actual_hash = hasher.finish()?;
        if actual_hash != expected_sha256 {
            return Err(format!(
                "Downloaded update failed SHA-256 verification (expected {expected_sha256}, got {actual_hash})"
            ));
        }
        Ok(())
    })();
    if let Err(err) = stage_result {
        let _ = fs::remove_file(staged);
        return Err(err);
    }
    Ok(())
}

pub fn install_update(info: &UpdateInfo) -> Result<PathBuf, String> {
    validate_download_url(&info.url)?;
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Couldn't locate current executable: {e}"))?;
    let parent = current_exe
        .parent()
        .ok_or_else(|| "Couldn't resolve executable directory".to_owned())?;
    let staged = parent.join(format!("lightpad-update-{}.tmp", std::process::id()));
    let backup = backup_path(&current_exe);

    stream_verified_to_file(&staged, &info.sha256, |on_chunk| {
        http_stream_with_accept(
            &info.url,
            MAX_BINARY_BYTES,
            None,
            UrlPolicy::TrustedDownloadHost,
            on_chunk,
        )
    })?;

    remove_file_with_retry(&backup, 5, Duration::from_millis(20));
    if let Err(error) = fs::rename(&current_exe, &backup) {
        let _ = fs::remove_file(&staged);
        return Err(format!("Couldn't prepare executable swap: {error}"));
    }
    if let Err(error) = fs::rename(&staged, &current_exe) {
        let _ = fs::rename(&backup, &current_exe);
        let _ = fs::remove_file(&staged);
        return Err(format!("Couldn't install new executable: {error}"));
    }
    Ok(current_exe)
}

pub fn relaunch(exe: &std::path::Path) -> Result<(), String> {
    Command::new(exe)
        .arg("--relaunch")
        .spawn()
        .map_err(|e| format!("Update installed, but couldn't relaunch Lightpad: {e}"))?;
    Ok(())
}

fn is_retryable_remove_error(err: &std::io::Error) -> bool {
    matches!(err.kind(), std::io::ErrorKind::PermissionDenied)
        || matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

fn remove_file_with_retry(path: &std::path::Path, attempts: usize, delay: Duration) {
    for attempt in 0..attempts {
        match fs::remove_file(path) {
            Ok(()) => return,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) if is_retryable_remove_error(&err) && attempt + 1 < attempts => {
                thread::sleep(delay);
            }
            Err(_) => return,
        }
    }
}

fn cleanup_old_binary_at(exe: &std::path::Path, attempts: usize, delay: Duration) {
    let backup = backup_path(exe);
    remove_file_with_retry(&backup, attempts, delay);
}

pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        cleanup_old_binary_at(&exe, OLD_CLEANUP_ATTEMPTS, OLD_CLEANUP_RETRY_DELAY);
    }
}

fn backup_path(exe: &std::path::Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::changelog::{build_combined_changelog, strip_markdown_links};
    use super::*;

    fn candidate(version: &str, source: &str) -> Option<(String, String)> {
        Some((version.to_owned(), source.to_owned()))
    }

    #[test]
    fn selects_highest_semver_across_stable_and_preview_feeds() {
        assert_eq!(
            combine_preview_candidates(
                "0.1.0",
                Ok(candidate("0.2.0", "stable")),
                Ok(candidate("0.3.0-beta.1", "preview")),
            )
            .unwrap()
            .as_deref(),
            Some("preview")
        );
        assert_eq!(
            combine_preview_candidates(
                "0.1.0",
                Ok(candidate("0.3.0", "stable")),
                Ok(candidate("0.3.0-beta.1", "preview")),
            )
            .unwrap()
            .as_deref(),
            Some("stable")
        );
        assert_eq!(
            combine_preview_candidates(
                "0.3.0-beta.2",
                Ok(candidate("0.2.0", "stable")),
                Ok(candidate("0.3.0-beta.10", "preview")),
            )
            .unwrap()
            .as_deref(),
            Some("preview")
        );
        assert_eq!(
            combine_preview_candidates(
                "0.3.0",
                Ok(candidate("0.3.0", "stable")),
                Ok(candidate("0.3.0-beta.1", "preview")),
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn failed_feed_does_not_hide_working_feed() {
        assert_eq!(
            combine_preview_candidates(
                "0.1.0",
                Err("offline".into()),
                Ok(candidate("0.2.0-beta.1", "preview")),
            )
            .unwrap()
            .as_deref(),
            Some("preview")
        );
        assert!(
            combine_preview_candidates::<String>("0.1.0", Err("a".into()), Err("b".into()),)
                .is_err()
        );
    }

    #[test]
    fn sha256_matches_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn validates_manifest_and_download_urls() {
        let valid = br#"{
            "version": "0.2.0",
            "notes": "Bug fixes",
            "url": "https://github.com/nushydude/lightpad/releases/download/v0.2.0/lightpad-windows-x64.exe",
            "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        }"#;
        let parsed = parse_manifest(valid, UpdateChannel::Stable).unwrap();
        assert_eq!(parsed.version, "0.2.0");
        assert_eq!(parsed.notes, "Bug fixes");

        assert!(validate_download_url("http://github.com/nushydude/lightpad/releases/x").is_err());
        assert!(validate_download_url("https://evil.example/lightpad.exe").is_err());
        assert!(validate_download_url("https://github.com/other/repo/releases/x").is_err());
    }

    #[test]
    fn formats_markdown_notes_into_clean_text() {
        let md = "## What's Changed\r\n\r\n### Features\r\n- **tabs:** Add `Ctrl+W` exit ([abc](https://github.com/nushydude/lightpad/pull/1))\r\n* __Bold__ item\r\n\r\n**Full Changelog**: https://github.com/nushydude/lightpad/compare/v0.8.1...v0.8.2\r\n";
        let formatted = format_markdown_notes(md);
        assert_eq!(
            formatted,
            "Features\n• tabs: Add Ctrl+W exit (abc)\n• Bold item"
        );
    }

    #[test]
    fn combines_multi_version_releases_and_falls_back_to_compare_commits() {
        let target = UpdateInfo {
            version: "0.8.3".into(),
            notes: "**Full Changelog**: https://github.com/nushydude/lightpad/compare/v0.8.2...v0.8.3".into(),
            changelog: String::new(),
            compare_url: String::new(),
            url: "https://github.com/nushydude/lightpad/releases/download/v0.8.3/lightpad-windows-x64.exe".into(),
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
            channel: UpdateChannel::Stable,
        };

        // Multi-version releases with rich bodies combine descending, excluding current, prereleases, and drafts.
        let releases = br####"[
            { "tag_name": "v0.8.4-rc.1", "draft": false, "prerelease": true, "body": "### Features\n- Preview only" },
            { "tag_name": "v0.8.3", "draft": false, "prerelease": false, "body": "### Features\n- Update dialog" },
            { "tag_name": "v0.8.2", "draft": false, "prerelease": false, "body": "### Improvements\n- Empty tab UX" },
            { "tag_name": "v0.8.1", "draft": false, "prerelease": false, "body": "### Bug Fixes\n- Live search" },
            { "tag_name": "v0.8.0", "draft": false, "prerelease": false, "body": "### Features\n- Hot Exit" },
            { "tag_name": "v0.8.3", "draft": true, "prerelease": false, "body": "### Draft\n- Should ignore" }
        ]"####;
        let (combined, has_empty) =
            build_combined_changelog("0.8.0", &target, Some(releases), None);
        assert!(!has_empty);
        assert!(combined.contains("v0.8.3\nFeatures\n• Update dialog"));
        assert!(combined.contains("v0.8.2\nImprovements\n• Empty tab UX"));
        assert!(combined.contains("v0.8.1\nBug Fixes\n• Live search"));
        assert!(!combined.contains("Hot Exit"));
        assert!(!combined.contains("Preview only"));
        assert!(!combined.contains("Should ignore"));

        // Older releases containing only Full Changelog links fall back to compare commits (newest first).
        let sparse_releases = br#"[
            { "tag_name": "v0.8.2", "draft": false, "prerelease": false, "body": "**Full Changelog**: https://github.com/nushydude/lightpad/compare/v0.8.1...v0.8.2" },
            { "tag_name": "v0.8.1", "draft": false, "prerelease": false, "body": "**Full Changelog**: https://github.com/nushydude/lightpad/compare/v0.8.0...v0.8.1" }
        ]"#;
        let compare = br#"{
            "commits": [
                { "commit": { "message": "feat(ux): add live search (v0.8.1)" } },
                { "commit": { "message": "feat(tabs): close app on last tab (v0.8.2)\n\nExtra details" } }
            ]
        }"#;
        let (fallback_text, had_empty) =
            build_combined_changelog("0.8.0", &target, Some(sparse_releases), Some(compare));
        assert!(had_empty);
        assert_eq!(
            fallback_text,
            "• tabs: Close app on last tab\n• ux: Add live search"
        );

        // Path traversal / userinfo tricks in download URLs are rejected.
        assert!(validate_download_url(
            "https://github.com/nushydude/lightpad/releases/../../../other/repo/releases/download/v1/x.exe"
        )
        .is_err());
        assert!(
            validate_download_url(
                "https://evil.example@github.com/nushydude/lightpad/releases/download/v1/x.exe"
            )
            .is_err()
        );

        // Bracketed prefixes before a markdown link stay intact.
        assert_eq!(
            strip_markdown_links("[UI] Fix bug ([abc](https://example.com))"),
            "[UI] Fix bug (abc)"
        );

        // Releases list with zero matching versions still signals needs_compare = true.
        let old_releases =
            br#"[{ "tag_name": "v0.7.0", "draft": false, "prerelease": false, "body": "Old" }]"#;
        let (_, needs_compare) =
            build_combined_changelog("0.8.0", &target, Some(old_releases), None);
        assert!(needs_compare);
    }

    #[test]
    fn semver_enforces_strict_semver2_characters_and_leading_zeros() {
        assert!(SemVer::parse("0.1.0").is_ok());
        assert!(SemVer::parse("v1.2.3-alpha.1+build.001").is_ok());
        assert!(SemVer::parse("1.2.3-0alpha.0").is_ok());

        for bad in [
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.2.3-01",
            "1.2.3-alpha.01",
            "1.2.3-alpha..1",
            "1.2.3-alpha_1",
            "1.2.3+build/../../evil",
            "1.2.3+build?x=1",
            "1.2.3+build#frag",
            "1.2.3++double",
            "1.2.3+",
            "1.2.3-",
            "+1.2.3",
            "1.+2.3",
            "1.2.3%20",
            "1.2.3/path",
            "vv1.2.3",
            "1.2",
            "1.2.3.4",
            "1.2.3-β",
        ] {
            assert!(
                SemVer::parse(bad).is_err(),
                "expected SemVer::parse({bad:?}) to fail"
            );
        }
    }

    #[test]
    fn download_url_normalizes_scheme_case_and_default_port() {
        assert!(
            validate_download_url(
                "HTTPS://github.com:443/nushydude/lightpad/releases/download/v0.2.0/app.exe"
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "Https://OBJECTS.GITHUBUSERCONTENT.COM:443/asset/file.exe?sig=abc"
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "https://release-assets.githubusercontent.com:443/asset/file.exe"
            )
            .is_ok()
        );
        // Non-443 ports and malformed host suffixes are rejected.
        assert!(
            validate_download_url(
                "https://github.com:8443/nushydude/lightpad/releases/download/v0.2.0/app.exe"
            )
            .is_err()
        );
        assert!(
            validate_download_url("https://objects.githubusercontent.com:444/asset/file.exe")
                .is_err()
        );
        assert!(
            validate_download_url(
                "https://github.com:443.evil.example/nushydude/lightpad/releases/download/v0.2.0/app.exe"
            )
            .is_err()
        );
        assert!(validate_download_url("https://github.com?x=1").is_err());
    }

    #[test]
    fn stream_verified_to_file_hashes_incrementally_and_cleans_up_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("lightpad-update.tmp");
        let expected = sha256_hex(b"hello world").unwrap();

        stream_verified_to_file(&staged, &expected, |on_chunk| {
            on_chunk(b"hello ")?;
            on_chunk(b"")?;
            on_chunk(b"world")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&staged).unwrap(), b"hello world");

        let bad_staged = dir.path().join("lightpad-bad.tmp");
        let err = stream_verified_to_file(&bad_staged, &expected, |on_chunk| {
            on_chunk(b"corrupted payload")
        })
        .unwrap_err();
        assert!(err.contains("SHA-256 verification"));
        assert!(!bad_staged.exists());

        let err_staged = dir.path().join("lightpad-err.tmp");
        let err = stream_verified_to_file(&err_staged, &expected, |on_chunk| {
            on_chunk(b"partial")?;
            Err("network reset".into())
        })
        .unwrap_err();
        assert_eq!(err, "network reset");
        assert!(!err_staged.exists());
    }

    #[test]
    fn cleanup_old_binary_retries_locked_file_and_skips_missing_fast() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("lightpad.exe");
        let old = backup_path(&exe);

        // Missing .old returns immediately without sleeping.
        let start = std::time::Instant::now();
        cleanup_old_binary_at(&exe, 20, Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_millis(200));

        // Locked .old (share_mode = 0) succeeds once the handle closes during retry window.
        fs::write(&old, b"old binary").unwrap();
        let locked = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&old)
            .unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            drop(locked);
        });
        cleanup_old_binary_at(&exe, 20, Duration::from_millis(40));
        releaser.join().unwrap();
        assert!(!old.exists());
    }

    #[test]
    fn parse_manifest_defers_changelog_enrichment() {
        let manifest = br####"{
            "version": "9.9.9",
            "notes": "### Features\n- Fast startup",
            "url": "https://github.com/nushydude/lightpad/releases/download/v9.9.9/lightpad.exe",
            "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        }"####;
        let info = parse_manifest(manifest, UpdateChannel::Stable).unwrap();
        // Manifest parsing preserves formatted notes immediately without calling GitHub APIs.
        assert_eq!(info.notes, "### Features\n- Fast startup");
        assert_eq!(info.changelog, "Features\n• Fast startup");
        assert!(info.compare_url.contains("v9.9.9"));
    }
}
