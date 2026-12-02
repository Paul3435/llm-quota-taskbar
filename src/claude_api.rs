//! Claude Code usage fetcher over native WinHTTP (system TLS + proxy, no extra HTTP crate).

use crate::model::{self, ProviderUsage};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Networking::WinHttp::*;

pub enum FetchError {
    Auth(String),
    RateLimited { retry_after_secs: Option<u64> },
    Other(String),
}

impl FetchError {
    pub fn message(&self) -> String {
        match self {
            FetchError::Auth(m) | FetchError::Other(m) => m.clone(),
            FetchError::RateLimited { .. } => "rate limited, backing off".into(),
        }
    }
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn credentials_path() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join(".claude").join(".credentials.json"))
}

pub fn credentials_mtime() -> Option<SystemTime> {
    std::fs::metadata(credentials_path()?).ok()?.modified().ok()
}

pub fn fetch_usage() -> Result<ProviderUsage, FetchError> {
    let path = credentials_path().ok_or_else(|| FetchError::Auth("no USERPROFILE".into()))?;
    let text = std::fs::read_to_string(&path)
        .map_err(|_| FetchError::Auth("Claude Code not logged in".into()))?;
    let creds = model::parse_claude_credentials(&text).map_err(FetchError::Auth)?;
    if creds.expires_at_ms.is_some_and(|e| e <= now_ms()) {
        return Err(FetchError::Auth("token expired, run claude".into()));
    }
    let (status, retry_after, body) = http_get(&creds.access_token).map_err(FetchError::Other)?;
    match status {
        200 => model::parse_claude_usage(&body).map_err(FetchError::Other),
        401 | 403 => Err(FetchError::Auth("token rejected, run claude".into())),
        429 => Err(FetchError::RateLimited {
            retry_after_secs: retry_after,
        }),
        s => Err(FetchError::Other(format!("HTTP {s}"))),
    }
}

fn http_get(token: &str) -> Result<(u32, Option<u64>, String), String> {
    unsafe {
        let agent = wide("llm-quota-taskbar/0.2");
        let session = Handle(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ));
        if session.0.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 15_000);
        let host = wide("api.anthropic.com");
        let conn = Handle(WinHttpConnect(
            session.0,
            host.as_ptr(),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ));
        if conn.0.is_null() {
            return Err("offline".into());
        }
        let (verb, path) = (wide("GET"), wide("/api/oauth/usage"));
        let req = Handle(WinHttpOpenRequest(
            conn.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err("request failed".into());
        }
        let headers = wide(&format!(
            "Authorization: Bearer {token}\r\nanthropic-beta: oauth-2025-04-20\r\n"
        ));
        if WinHttpSendRequest(req.0, headers.as_ptr(), u32::MAX, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(req.0, null_mut()) == 0
        {
            return Err("offline".into());
        }

        let mut status: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            &mut status as *mut u32 as *mut c_void,
            &mut size,
            null_mut(),
        );

        let retry_after = if status == 429 {
            let mut ra: u32 = 0;
            let mut ra_size = std::mem::size_of::<u32>() as u32;
            let ok = WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_RETRY_AFTER | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut ra as *mut u32 as *mut c_void,
                &mut ra_size,
                null_mut(),
            );
            if ok != 0 && ra > 0 {
                Some((ra as u64).clamp(60, 900))
            } else {
                None
            }
        } else {
            None
        };

        let mut body = Vec::new();
        loop {
            let mut avail = 0u32;
            if WinHttpQueryDataAvailable(req.0, &mut avail) == 0 || avail == 0 {
                break;
            }
            let capped = avail.min(64 * 1024);
            let mut buf = vec![0u8; capped as usize];
            let mut read = 0u32;
            if WinHttpReadData(req.0, buf.as_mut_ptr() as *mut c_void, capped, &mut read) == 0
                || read == 0
            {
                break;
            }
            body.extend_from_slice(&buf[..read as usize]);
            if body.len() > 256 * 1024 {
                break;
            }
        }
        Ok((
            status,
            retry_after,
            String::from_utf8_lossy(&body).into_owned(),
        ))
    }
}
