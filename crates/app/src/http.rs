//! Minimal HTTPS GET over `WinHTTP`: Windows' own TLS and proxy settings, no extra dependencies.
//!
//! Only `https://` URLs are accepted, redirects are followed (`WinHTTP` refuses HTTPS-to-HTTP ones by
//! default) and bodies are capped. Integrity does not rest on this layer: the updater verifies
//! everything it downloads against the signed release manifest.

use std::ffi::c_void;

use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
    WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Milliseconds allowed for name resolution, connecting, sending and each receive.
const TIMEOUTS_MS: (i32, i32, i32, i32) = (15_000, 15_000, 30_000, 60_000);

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("only https:// URLs are allowed: {0}")]
    NotHttps(String),
    #[error("the server answered HTTP {0}")]
    Status(u32),
    #[error("the response is larger than {0} bytes")]
    TooLarge(u64),
    #[error("{0}")]
    Win32(#[from] windows::core::Error),
}

/// Downloads `url` (following redirects) and returns the body, refusing more than `limit` bytes.
pub fn get(url: &str, limit: u64) -> Result<Vec<u8>, HttpError> {
    let (host, path) = split_https(url).ok_or_else(|| HttpError::NotHttps(url.to_owned()))?;
    let agent = HSTRING::from(format!("autogamma/{}", crate::VERSION));

    // SAFETY: valid strings; null proxy names select the automatic proxy configuration.
    let session = Handle::new(unsafe {
        WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0)
    })?;
    let protocols = (WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3).to_ne_bytes();
    // SAFETY: a live session handle and a DWORD option buffer.
    unsafe { WinHttpSetOption(Some(session.0), WINHTTP_OPTION_SECURE_PROTOCOLS, Some(&protocols)) }?;
    let (resolve, connect, send, receive) = TIMEOUTS_MS;
    // SAFETY: a live session handle.
    unsafe { WinHttpSetTimeouts(session.0, resolve, connect, send, receive) }?;

    // SAFETY: a live session handle and a valid host name.
    let connection = Handle::new(unsafe {
        WinHttpConnect(session.0, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0)
    })?;
    // SAFETY: a live connection handle and valid strings; null version, referrer and accept types
    // select HTTP/1.1, none and any.
    let request = Handle::new(unsafe {
        WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    })?;
    // SAFETY: a live request handle with no extra headers or body.
    unsafe { WinHttpSendRequest(request.0, None, None, 0, 0, 0) }?;
    // SAFETY: a live, sent request.
    unsafe { WinHttpReceiveResponse(request.0, std::ptr::null_mut()) }?;

    let mut status = 0u32;
    let mut size = u32::try_from(size_of::<u32>()).expect("4 fits");
    // SAFETY: a live request with a response; `status` is a DWORD buffer of `size` bytes.
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &raw mut size,
            std::ptr::null_mut(),
        )
    }?;
    if status != 200 {
        return Err(HttpError::Status(status));
    }

    let mut body = Vec::new();
    loop {
        let mut available = 0u32;
        // SAFETY: a live request; valid out pointer.
        unsafe { WinHttpQueryDataAvailable(request.0, &raw mut available) }?;
        if available == 0 {
            return Ok(body);
        }
        let start = body.len();
        if (start as u64).saturating_add(u64::from(available)) > limit {
            return Err(HttpError::TooLarge(limit));
        }
        body.resize(start + available as usize, 0);
        let mut read = 0u32;
        // SAFETY: the buffer has `available` writable bytes from `start`.
        unsafe { WinHttpReadData(request.0, body[start..].as_mut_ptr().cast(), available, &raw mut read) }?;
        body.truncate(start + read as usize);
    }
}

/// `https://host/path?query` into (`host`, `/path?query`).
fn split_https(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.find('/').map_or((rest, "/"), |i| rest.split_at(i));
    let plain_host =
        !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    plain_host.then_some((host, path))
}

/// A `WinHTTP` handle, closed on drop.
struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> windows::core::Result<Self> {
        if raw.is_null() { Err(windows::core::Error::from_thread()) } else { Ok(Self(raw)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle WinHTTP gave us, closed once; children are dropped before their parents.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_https_urls_split() {
        assert_eq!(
            split_https("https://github.com/Crunging/autogamma/releases"),
            Some(("github.com", "/Crunging/autogamma/releases"))
        );
        assert_eq!(split_https("https://example.com"), Some(("example.com", "/")));
        assert_eq!(split_https("http://github.com/x"), None);
        assert_eq!(split_https("https://user@evil.com/x"), None, "no credentials");
        assert_eq!(split_https("https://github.com:8443/x"), None, "no ports");
        assert_eq!(split_https("https:///x"), None);
    }

    #[test]
    #[ignore = "network: fetches the latest published manifest"]
    fn fetches_from_github() {
        let url =
            format!("{}/latest/download/{}", crate::update::RELEASES_URL, autogamma_release::MANIFEST_NAME);
        let body = get(&url, autogamma_release::MAX_MANIFEST_SIZE).unwrap();
        assert!(body.starts_with(b"version = "), "{}", String::from_utf8_lossy(&body));
    }
}
