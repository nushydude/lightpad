use std::{
    ffi::c_void,
    mem::zeroed,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{Networking::WinHttp::*, Security::Cryptography::*};
use windows_sys::w;

use super::{validate_download_url, validate_https_url};
use crate::editor::wide;

const USER_AGENT: &str = concat!("Lightpad/", env!("CARGO_PKG_VERSION"));
const INTERNET_SCHEME_HTTPS: i32 = 2;
const MAX_REDIRECTS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UrlPolicy {
    AnyHttps,
    TrustedDownloadHost,
}

fn validate_url_for_policy(url: &str, policy: UrlPolicy) -> Result<(), String> {
    match policy {
        UrlPolicy::AnyHttps => validate_https_url(url),
        UrlPolicy::TrustedDownloadHost => validate_download_url(url),
    }
}

fn is_redirect_status(status: u32) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn resolve_redirect_url(base_url: &str, location: &str) -> Result<String, String> {
    let location = location.trim_matches(|c: char| c == ' ' || c == '\t');
    if location.is_empty() {
        return Err("Redirect response is missing Location header".into());
    }
    if location
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'\\')
    {
        return Err("Redirect URL contains invalid characters".into());
    }

    // Scheme-relative URL (e.g. //objects.githubusercontent.com/...)
    if location.starts_with("//") {
        let (scheme, _) = base_url
            .split_once("://")
            .ok_or_else(|| "Invalid base URL for redirect".to_owned())?;
        return Ok(format!("{scheme}:{location}"));
    }

    // Check whether location specifies an explicit scheme before any path/query/fragment.
    let prefix_end = location.find(['/', '?', '#']).unwrap_or(location.len());
    let prefix = &location[..prefix_end];
    if let Some((scheme, _)) = prefix.split_once(':') {
        if !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Ok(location.to_owned());
        }
    }

    let (_, base_rest) = base_url
        .split_once("://")
        .ok_or_else(|| "Invalid base URL for redirect".to_owned())?;
    let (authority, base_path_and_more) = match base_rest.find(['/', '?', '#']) {
        Some(idx) => (&base_rest[..idx], &base_rest[idx..]),
        None => (base_rest, "/"),
    };
    let base_path = base_path_and_more.split(['?', '#']).next().unwrap_or("/");
    let base_path = if base_path.is_empty() { "/" } else { base_path };

    if location.starts_with('/') {
        Ok(format!("https://{authority}{location}"))
    } else if location.starts_with('?') || location.starts_with('#') {
        Ok(format!("https://{authority}{base_path}{location}"))
    } else {
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        Ok(format!("https://{authority}{dir}{location}"))
    }
}

fn strip_url_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

struct InternetHandle(*mut c_void);

impl Drop for InternetHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

struct AlgHandle(BCRYPT_ALG_HANDLE);
impl Drop for AlgHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
        }
    }
}

struct HashHandle(BCRYPT_HASH_HANDLE);
impl Drop for HashHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { BCryptDestroyHash(self.0) };
        }
    }
}

pub(super) struct Sha256Hasher {
    // Destroy hash handle before closing its algorithm provider.
    hash: HashHandle,
    _alg: AlgHandle,
}

impl Sha256Hasher {
    pub(super) fn new() -> Result<Self, String> {
        let mut alg_raw: BCRYPT_ALG_HANDLE = null_mut();
        let status = unsafe {
            BCryptOpenAlgorithmProvider(&mut alg_raw, BCRYPT_SHA256_ALGORITHM, null(), 0)
        };
        if status < 0 {
            return Err(format!("BCryptOpenAlgorithmProvider failed ({status:#x})"));
        }
        let alg = AlgHandle(alg_raw);

        let mut hash_raw: BCRYPT_HASH_HANDLE = null_mut();
        let status =
            unsafe { BCryptCreateHash(alg.0, &mut hash_raw, null_mut(), 0, null_mut(), 0, 0) };
        if status < 0 {
            return Err(format!("BCryptCreateHash failed ({status:#x})"));
        }
        let hash = HashHandle(hash_raw);

        Ok(Self { hash, _alg: alg })
    }

    pub(super) fn update(&mut self, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(1024 * 1024) {
            let status =
                unsafe { BCryptHashData(self.hash.0, chunk.as_ptr(), chunk.len() as u32, 0) };
            if status < 0 {
                return Err(format!("BCryptHashData failed ({status:#x})"));
            }
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<String, String> {
        let mut digest = [0u8; 32];
        let status =
            unsafe { BCryptFinishHash(self.hash.0, digest.as_mut_ptr(), digest.len() as u32, 0) };
        if status < 0 {
            return Err(format!("BCryptFinishHash failed ({status:#x})"));
        }
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Ok(hex)
    }
}

struct ParsedHttpsUrl {
    host: Vec<u16>,
    path: Vec<u16>,
    port: u16,
}

fn crack_https_url(url: &str) -> Result<ParsedHttpsUrl, String> {
    let url_wide = wide(url);
    let mut parts: URL_COMPONENTS = unsafe { zeroed() };
    parts.dwStructSize = std::mem::size_of::<URL_COMPONENTS>() as u32;
    parts.dwHostNameLength = u32::MAX;
    parts.dwUrlPathLength = u32::MAX;
    parts.dwExtraInfoLength = u32::MAX;

    if unsafe { WinHttpCrackUrl(url_wide.as_ptr(), 0, 0, &mut parts) } == 0 {
        return Err("Invalid update URL".into());
    }
    if parts.nScheme != INTERNET_SCHEME_HTTPS
        || parts.lpszHostName.is_null()
        || parts.dwHostNameLength == 0
    {
        return Err("Update endpoint must use HTTPS".into());
    }

    let host_slice =
        unsafe { std::slice::from_raw_parts(parts.lpszHostName, parts.dwHostNameLength as usize) };
    let mut host = Vec::with_capacity(host_slice.len() + 1);
    host.extend_from_slice(host_slice);
    host.push(0);

    let path_slice = if !parts.lpszUrlPath.is_null() && parts.dwUrlPathLength > 0 {
        unsafe { std::slice::from_raw_parts(parts.lpszUrlPath, parts.dwUrlPathLength as usize) }
    } else {
        &[]
    };
    let extra_slice = if !parts.lpszExtraInfo.is_null() && parts.dwExtraInfoLength > 0 {
        unsafe { std::slice::from_raw_parts(parts.lpszExtraInfo, parts.dwExtraInfoLength as usize) }
    } else {
        &[]
    };
    let mut path = Vec::with_capacity(path_slice.len() + extra_slice.len() + 2);
    path.extend_from_slice(path_slice);
    path.extend_from_slice(extra_slice);
    if path.is_empty() {
        path.push(b'/' as u16);
    }
    path.push(0);

    Ok(ParsedHttpsUrl {
        host,
        path,
        port: parts.nPort,
    })
}

fn query_final_url(request: *mut c_void) -> Option<String> {
    let mut bytes: u32 = 0;
    unsafe { WinHttpQueryOption(request, WINHTTP_OPTION_URL, null_mut(), &mut bytes) };
    if bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let ok = unsafe {
        WinHttpQueryOption(
            request,
            WINHTTP_OPTION_URL,
            buf.as_mut_ptr() as *mut c_void,
            &mut bytes,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16(&buf[..len]).ok()
}

fn read_location_header(request: *mut c_void) -> Result<String, String> {
    let mut bytes: u32 = 0;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            null(),
            null_mut(),
            &mut bytes,
            null_mut(),
        )
    };
    if bytes < 2 {
        return Err("Redirect response is missing Location header".into());
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            null(),
            buf.as_mut_ptr() as *mut c_void,
            &mut bytes,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err("Couldn't read redirect Location header".into());
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16(&buf[..len]).map_err(|_| "Redirect Location header is invalid UTF-16".into())
}

fn read_http_status(request: *mut c_void) -> Result<u32, String> {
    let mut status: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    if unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            null_mut(),
        )
    } == 0
    {
        return Err("Couldn't read HTTP status code".into());
    }
    Ok(status)
}

fn stream_response_body(
    request: *mut c_void,
    max_bytes: usize,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut total: usize = 0;
    let mut chunk = vec![0u8; 32 * 1024];
    loop {
        let mut available: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(request, &mut available) } == 0 {
            return Err("Error reading update response".into());
        }
        if available == 0 {
            break;
        }
        let to_read = (available as usize).min(chunk.len()) as u32;
        let mut read: u32 = 0;
        if unsafe {
            WinHttpReadData(
                request,
                chunk.as_mut_ptr() as *mut c_void,
                to_read,
                &mut read,
            )
        } == 0
        {
            return Err("Error downloading update data".into());
        }
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as usize);
        if total > max_bytes {
            return Err("Update payload exceeded size limit".into());
        }
        on_chunk(&chunk[..read as usize])?;
    }
    Ok(())
}

pub(super) fn http_get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    http_get_with_accept(url, max_bytes, None, UrlPolicy::AnyHttps)
}

pub(super) fn http_get_with_accept(
    url: &str,
    max_bytes: usize,
    accept_header: Option<&str>,
    url_policy: UrlPolicy,
) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    http_stream_with_accept(url, max_bytes, accept_header, url_policy, |chunk| {
        output.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(output)
}

pub(super) fn http_stream_with_accept(
    url: &str,
    max_bytes: usize,
    accept_header: Option<&str>,
    url_policy: UrlPolicy,
    on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let agent = wide(USER_AGENT);
    let session = InternetHandle(unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("Couldn't initialize Windows HTTP session".into());
    }
    unsafe {
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
    }

    let header_wide = accept_header.map(wide);
    let (header_ptr, header_len) = match &header_wide {
        Some(buf) => (buf.as_ptr(), (buf.len().saturating_sub(1)) as u32),
        None => (null(), 0),
    };

    let mut current_url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        validate_url_for_policy(&current_url, url_policy)?;
        let parsed = crack_https_url(strip_url_fragment(&current_url))?;

        let connection = InternetHandle(unsafe {
            WinHttpConnect(session.0, parsed.host.as_ptr(), parsed.port, 0)
        });
        if connection.0.is_null() {
            return Err("Couldn't connect to update server".into());
        }

        let request = InternetHandle(unsafe {
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                parsed.path.as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE,
            )
        });
        if request.0.is_null() {
            return Err("Couldn't open HTTPS request".into());
        }

        let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        if unsafe {
            WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                &redirect_policy as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            )
        } == 0
        {
            return Err("Couldn't disable automatic HTTP redirects".into());
        }

        if unsafe { WinHttpSendRequest(request.0, header_ptr, header_len, null(), 0, 0, 0) } == 0 {
            return Err("Couldn't reach GitHub releases".into());
        }
        if unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0 {
            return Err("No response from update server".into());
        }

        if let Some(final_url) = query_final_url(request.0) {
            validate_url_for_policy(&final_url, url_policy)?;
        } else if url_policy == UrlPolicy::TrustedDownloadHost {
            return Err("Couldn't verify update URL".to_owned());
        }

        let status = read_http_status(request.0)?;
        if is_redirect_status(status) {
            let location = read_location_header(request.0)?;
            let next_url = resolve_redirect_url(&current_url, &location)?;
            validate_url_for_policy(&next_url, url_policy)?;
            current_url = next_url;
            continue;
        }
        if status != 200 {
            return Err(format!("Update server returned HTTP {status}"));
        }
        return stream_response_body(request.0, max_bytes, on_chunk);
    }
    Err("Too many redirects while contacting update server".into())
}

#[cfg(test)]
pub fn sha256_hex(data: &[u8]) -> Result<String, String> {
    let mut hasher = Sha256Hasher::new()?;
    hasher.update(data)?;
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_and_validates_redirect_targets_against_policy() {
        let base = "https://github.com/nushydude/lightpad/releases/download/v0.2.0/lightpad.exe";

        // Absolute trusted redirect (mixed-case scheme + :443).
        let target = resolve_redirect_url(
            base,
            "HTTPS://objects.githubusercontent.com:443/github-production-release-asset/123?sig=abc",
        )
        .unwrap();
        assert!(validate_url_for_policy(&target, UrlPolicy::TrustedDownloadHost).is_ok());

        // Scheme-relative redirect inherits HTTPS.
        let scheme_rel = resolve_redirect_url(
            base,
            "//release-assets.githubusercontent.com/asset/lightpad.exe",
        )
        .unwrap();
        assert_eq!(
            scheme_rel,
            "https://release-assets.githubusercontent.com/asset/lightpad.exe"
        );
        assert!(validate_url_for_policy(&scheme_rel, UrlPolicy::TrustedDownloadHost).is_ok());

        // Root-relative redirect stays on current host.
        let root_rel =
            resolve_redirect_url(base, "/nushydude/lightpad/releases/download/v0.2.1/app.exe")
                .unwrap();
        assert_eq!(
            root_rel,
            "https://github.com/nushydude/lightpad/releases/download/v0.2.1/app.exe"
        );
        assert!(validate_url_for_policy(&root_rel, UrlPolicy::TrustedDownloadHost).is_ok());

        // Root-relative redirect escaping repo releases is rejected.
        let escape = resolve_redirect_url(base, "/other/repo/releases/download/v1/x.exe").unwrap();
        assert!(validate_url_for_policy(&escape, UrlPolicy::TrustedDownloadHost).is_err());

        // Relative path redirect resolves against directory.
        let rel = resolve_redirect_url(base, "renamed.exe").unwrap();
        assert_eq!(
            rel,
            "https://github.com/nushydude/lightpad/releases/download/v0.2.0/renamed.exe"
        );
        assert!(validate_url_for_policy(&rel, UrlPolicy::TrustedDownloadHost).is_ok());

        // Relative traversal redirect is rejected by URL policy.
        let traversal = resolve_redirect_url(base, "../../../../other/repo/releases/x").unwrap();
        assert!(validate_url_for_policy(&traversal, UrlPolicy::TrustedDownloadHost).is_err());

        // Downgrade to HTTP is rejected for both policies.
        let downgrade =
            resolve_redirect_url(base, "http://objects.githubusercontent.com/x").unwrap();
        assert!(validate_url_for_policy(&downgrade, UrlPolicy::TrustedDownloadHost).is_err());
        assert!(validate_url_for_policy(&downgrade, UrlPolicy::AnyHttps).is_err());

        // Untrusted host is rejected for TrustedDownloadHost but allowed for AnyHttps.
        let other = resolve_redirect_url(base, "https://example.com:443/path").unwrap();
        assert!(validate_url_for_policy(&other, UrlPolicy::TrustedDownloadHost).is_err());
        assert!(validate_url_for_policy(&other, UrlPolicy::AnyHttps).is_ok());

        // Non-HTTPS schemes, userinfo, control chars, backslashes rejected.
        let js = resolve_redirect_url(base, "javascript:alert(1)").unwrap();
        assert!(validate_url_for_policy(&js, UrlPolicy::AnyHttps).is_err());
        assert!(resolve_redirect_url(base, "https://evil.com/\r\nInjected: 1").is_err());
        assert!(resolve_redirect_url(base, "https://github.com\\evil.com/x").is_err());
        assert!(
            validate_url_for_policy("https://user@example.com/a", UrlPolicy::AnyHttps).is_err()
        );
        assert!(validate_url_for_policy("https://[::1]:443/a", UrlPolicy::AnyHttps).is_ok());
        assert!(validate_url_for_policy("https://[::1]:0/a", UrlPolicy::AnyHttps).is_err());
        assert!(
            validate_url_for_policy("https://[::1]:443/a", UrlPolicy::TrustedDownloadHost).is_err()
        );
    }

    #[test]
    fn incremental_sha256_hasher_matches_one_shot_across_chunks() {
        let mut hasher = Sha256Hasher::new().unwrap();
        hasher.update(b"a").unwrap();
        hasher.update(b"").unwrap();
        hasher.update(b"bc").unwrap();
        assert_eq!(
            hasher.finish().unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
