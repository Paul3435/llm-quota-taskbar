//! ChatGPT / Codex usage fetcher over native WinHTTP.
//!
//! Reads `%USERPROFILE%\.codex\auth.json` read-only and queries
//! `https://chatgpt.com/backend-api/wham/usage`.

use crate::claude_api::{wide, FetchError};
use crate::model::{self, ProviderUsage};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Networking::WinHttp::*;

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn credentials_path() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".codex").join("auth.json"))
}

pub fn credentials_mtime() -> Option<SystemTime> {
    std::fs::metadata(credentials_path()?).ok()?.modified().ok()
}

pub fn fetch_usage() -> Result<ProviderUsage, FetchError> {
    let path = credentials_path().ok_or_else(|| FetchError::Auth("no USERPROFILE".into()))?;
    let text = std::fs::read_to_string(&path)
        .map_err(|_| FetchError::Auth("Codex not logged in".into()))?;
    let creds = model::parse_chatgpt_credentials(&text).map_err(FetchError::Auth)?;
    let (status, retry_after, body) =
        http_get(&creds.access_token, creds.account_id.as_deref()).map_err(FetchError::Other)?;
    match status {
        200 => model::parse_chatgpt_usage(&body, now_secs()).map_err(FetchError::Other),
        401 | 403 => Err(FetchError::Auth("token expired, run codex".into())),
        429 => Err(FetchError::RateLimited {
            retry_after_secs: retry_after,
        }),
        s => Err(FetchError::Other(format!("HTTP {s}"))),
    }
}

fn http_get(token: &str, account_id: Option<&str>) -> Result<(u32, Option<u64>, String), String> {
    unsafe {
        let agent = wide("llm-quota-taskbar/0.3");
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
        let host = wide("chatgpt.com");
        let conn = Handle(WinHttpConnect(
            session.0,
            host.as_ptr(),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ));
        if conn.0.is_null() {
            return Err("offline".into());
        }
        let (verb, path) = (wide("GET"), wide("/backend-api/wham/usage"));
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
        let mut hdr = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");
        if let Some(acct) = account_id {
            hdr.push_str(&format!("ChatGPT-Account-Id: {acct}\r\n"));
        }
        let headers = wide(&hdr);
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
