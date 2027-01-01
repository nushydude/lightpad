use std::{
    ffi::c_void,
    mem::zeroed,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{Networking::WinHttp::*, Security::Cryptography::*};
use windows_sys::w;

use super::validate_download_url;
use crate::editor::wide;

const USER_AGENT: &str = concat!("Lightpad/", env!("CARGO_PKG_VERSION"));
const INTERNET_SCHEME_HTTPS: i32 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UrlPolicy {
    AnyHttps,
    TrustedDownloadHost,
}

struct InternetHandle(*mut c_void);

impl Drop for InternetHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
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

fn read_response_body(request: *mut c_void, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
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
        if output.len().saturating_add(read as usize) > max_bytes {
            return Err("Update payload exceeded size limit".into());
        }
        output.extend_from_slice(&chunk[..read as usize]);
    }
    Ok(output)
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
    let parsed = crack_https_url(url)?;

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

    let connection =
        InternetHandle(unsafe { WinHttpConnect(session.0, parsed.host.as_ptr(), parsed.port, 0) });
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

    let header_wide = accept_header.map(wide);
    let (header_ptr, header_len) = match &header_wide {
        Some(buf) => (buf.as_ptr(), (buf.len().saturating_sub(1)) as u32),
        None => (null(), 0),
    };
    if unsafe { WinHttpSendRequest(request.0, header_ptr, header_len, null(), 0, 0, 0) } == 0 {
        return Err("Couldn't reach GitHub releases".into());
    }
    if unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0 {
        return Err("No response from update server".into());
    }
    if url_policy == UrlPolicy::TrustedDownloadHost {
        let final_url = query_final_url(request.0)
            .ok_or_else(|| "Couldn't verify redirected update URL".to_owned())?;
        validate_download_url(&final_url)?;
    }

    let status = read_http_status(request.0)?;
    if status != 200 {
        return Err(format!("Update server returned HTTP {status}"));
    }
    read_response_body(request.0, max_bytes)
}

pub fn sha256_hex(data: &[u8]) -> Result<String, String> {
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

    let mut alg_raw: BCRYPT_ALG_HANDLE = null_mut();
    let status =
        unsafe { BCryptOpenAlgorithmProvider(&mut alg_raw, BCRYPT_SHA256_ALGORITHM, null(), 0) };
    if status < 0 {
        return Err(format!("BCryptOpenAlgorithmProvider failed ({status:#x})"));
    }
    let alg = AlgHandle(alg_raw);

    let mut hash_raw: BCRYPT_HASH_HANDLE = null_mut();
    let status = unsafe { BCryptCreateHash(alg.0, &mut hash_raw, null_mut(), 0, null_mut(), 0, 0) };
    if status < 0 {
        return Err(format!("BCryptCreateHash failed ({status:#x})"));
    }
    let hash = HashHandle(hash_raw);

    for chunk in data.chunks(1024 * 1024) {
        let status = unsafe { BCryptHashData(hash.0, chunk.as_ptr(), chunk.len() as u32, 0) };
        if status < 0 {
            return Err(format!("BCryptHashData failed ({status:#x})"));
        }
    }

    let mut digest = [0u8; 32];
    let status = unsafe { BCryptFinishHash(hash.0, digest.as_mut_ptr(), digest.len() as u32, 0) };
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
