//! Google Gemini / Antigravity usage fetcher via the official Google-signed `agy.exe` CLI.
//!
//! Uses `agy.exe -p "/usage" --output-format json --print-timeout 20s --log-file NUL` so
//! authentication stays 100% inside Google's own signed CLI (never extracting or touching
//! OAuth tokens from Windows Credential Manager). Spawns hidden (`CREATE_NO_WINDOW`) inside
//! a kill-on-close Windows Job Object with a clean environment.

use crate::model::{self, ProviderUsage};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Cryptography::*;
use windows_sys::Win32::Security::WinTrust::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::*;

const MAX_STDOUT: usize = 256 * 1024;
const TIMEOUT_SECS: u64 = 25;

static CACHED_AGY: OnceLock<PathBuf> = OnceLock::new();

fn wide_os(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

impl Handle {
    fn into_file(mut self) -> File {
        let h = self.0;
        self.0 = null_mut();
        unsafe { File::from_raw_handle(h) }
    }
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let l = PathBuf::from(local);
        out.push(l.join("agy").join("bin").join("agy.exe"));
        out.push(l.join("Antigravity").join("bin").join("agy.exe"));
        out.push(l.join("Antigravity").join("agy.exe"));
        out.push(l.join("Programs").join("agy").join("bin").join("agy.exe"));
        out.push(
            l.join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join("agy.exe"),
        );
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        out.push(PathBuf::from(home).join(".local").join("bin").join("agy.exe"));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("agy.exe");
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Offline Authenticode check requiring a valid signature by "Google LLC".
fn verify_google_signature(exe: &Path) -> bool {
    let name = wide_os(exe);
    unsafe {
        let mut file: WINTRUST_FILE_INFO = zeroed();
        file.cbStruct = size_of::<WINTRUST_FILE_INFO>() as u32;
        file.pcwszFilePath = name.as_ptr();

        let mut data: WINTRUST_DATA = zeroed();
        data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut file;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        data.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;

        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let valid = WinVerifyTrust(
            INVALID_HANDLE_VALUE as _,
            &mut action,
            &mut data as *mut _ as _,
        ) == 0;

        let mut is_google = false;
        if valid {
            let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
            if !prov.is_null() {
                let signer = WTHelperGetProvSignerFromChain(prov, 0, 0, 0);
                if !signer.is_null()
                    && (*signer).csCertChain > 0
                    && !(*signer).pasCertChain.is_null()
                {
                    let cert = (*(*signer).pasCertChain).pCert;
                    let mut buf = [0u16; 128];
                    let n = CertGetNameStringW(
                        cert,
                        CERT_NAME_SIMPLE_DISPLAY_TYPE,
                        0,
                        null(),
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                    );
                    if n > 1 && n <= buf.len() as u32 {
                        is_google =
                            String::from_utf16_lossy(&buf[..n as usize - 1]) == "Google LLC";
                    }
                }
            }
        }

        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(
            INVALID_HANDLE_VALUE as _,
            &mut action,
            &mut data as *mut _ as _,
        );
        valid && is_google
    }
}

fn discover_agy() -> Result<&'static Path, String> {
    if let Some(p) = CACHED_AGY.get() {
        if p.is_file() {
            return Ok(p.as_path());
        }
    }
    for path in candidate_paths() {
        if path.is_file() && verify_google_signature(&path) {
            let _ = CACHED_AGY.set(path);
            if let Some(p) = CACHED_AGY.get() {
                return Ok(p.as_path());
            }
        }
    }
    Err("agy CLI not found".into())
}

fn build_clean_env() -> Vec<u16> {
    // Inherit normal Windows user environment, stripping SSH_* (which makes agy skip
    // Windows Credential Manager) and nested ANTIGRAVITY_*/GEMINI_* session overrides.
    let mut vars: BTreeMap<String, OsString> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let ku = k.to_string_lossy().to_ascii_uppercase();
        if ku.starts_with("SSH_")
            || ku.starts_with("ANTIGRAVITY_")
            || ku.starts_with("GEMINI_")
        {
            continue;
        }
        vars.insert(k.to_string_lossy().into_owned(), v);
    }
    vars.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), OsString::from("true"));

    let mut block = Vec::new();
    for (k, v) in vars {
        block.extend(OsStr::new(&k).encode_wide());
        block.push(b'=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn quote_arg(s: &OsStr) -> Vec<u16> {
    let mut out = vec![b'"' as u16];
    let mut slashes = 0usize;
    for c in s.encode_wide() {
        if c == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        if c == b'"' as u16 {
            for _ in 0..(slashes * 2 + 1) {
                out.push(b'\\' as u16);
            }
        } else {
            for _ in 0..slashes {
                out.push(b'\\' as u16);
            }
        }
        slashes = 0;
        out.push(c);
    }
    for _ in 0..(slashes * 2) {
        out.push(b'\\' as u16);
    }
    out.push(b'"' as u16);
    out
}

pub fn fetch_usage() -> Result<ProviderUsage, String> {
    let exe = discover_agy()?;
    let (stdout, stderr, exit_code) = run_agy_usage(exe)?;

    // Check stdout first even if exit_code != 0 (agy may return structured JSON error).
    if !stdout.trim().is_empty() {
        if let Ok(u) = model::parse_google_usage(&stdout) {
            return Ok(u);
        }
        if let Err(e) = model::parse_google_usage(&stdout) {
            if exit_code == 0 {
                return Err(e);
            }
        }
    }

    let err_lc = stderr.to_ascii_lowercase();
    if err_lc.contains("authentication required")
        || err_lc.contains("please sign in")
        || err_lc.contains("log in")
    {
        return Err("not signed in, run agy".into());
    }
    if exit_code != 0 {
        return Err(format!("agy exit {exit_code}"));
    }
    Err("empty agy response".into())
}

fn run_agy_usage(exe: &Path) -> Result<(String, String, u32), String> {
    unsafe {
        let mut sa: windows_sys::Win32::Security::SECURITY_ATTRIBUTES = zeroed();
        sa.nLength = size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>() as u32;
        sa.bInheritHandle = 1;

        let (mut out_r, mut out_w) = (null_mut(), null_mut());
        let (mut err_r, mut err_w) = (null_mut(), null_mut());
        let (mut in_r, mut in_w) = (null_mut(), null_mut());
        if CreatePipe(&mut out_r, &mut out_w, &sa, 0) == 0
            || CreatePipe(&mut err_r, &mut err_w, &sa, 0) == 0
            || CreatePipe(&mut in_r, &mut in_w, &sa, 0) == 0
        {
            return Err("pipe creation failed".into());
        }
        // Read ends and stdin write end must NOT be inherited by child.
        SetHandleInformation(out_r, HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(err_r, HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(in_w, HANDLE_FLAG_INHERIT, 0);

        let out_r = Handle(out_r);
        let out_w = Handle(out_w);
        let err_r = Handle(err_r);
        let err_w = Handle(err_w);
        let in_r = Handle(in_r);
        // Close stdin write end immediately so agy sees EOF if it ever prompts for auth!
        drop(Handle(in_w));

        let job = Handle(CreateJobObjectW(null(), null()));
        if job.0.is_null() {
            return Err("job object failed".into());
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as _,
            size_of_val(&limits) as u32,
        );

        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = in_r.0;
        si.hStdOutput = out_w.0;
        si.hStdError = err_w.0;

        let mut cmd = Vec::new();
        for arg in [
            exe.as_os_str(),
            OsStr::new("-p"),
            OsStr::new("/usage"),
            OsStr::new("--output-format"),
            OsStr::new("json"),
            OsStr::new("--print-timeout"),
            OsStr::new("20s"),
            OsStr::new("--log-file"),
            OsStr::new("NUL"),
        ] {
            if !cmd.is_empty() {
                cmd.push(b' ' as u16);
            }
            cmd.extend(quote_arg(arg));
        }
        cmd.push(0);

        let mut env = build_clean_env();
        let mut pi: PROCESS_INFORMATION = zeroed();
        let ok = CreateProcessW(
            wide_os(exe).as_ptr(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            1, // inherit stdout/stderr/stdin handles
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            env.as_mut_ptr() as _,
            null(),
            &si,
            &mut pi,
        );

        // Close parent's copies of child pipe ends so readers see EOF when child exits.
        drop(out_w);
        drop(err_w);
        drop(in_r);

        if ok == 0 {
            return Err("failed to launch agy".into());
        }
        let proc_h = Handle(pi.hProcess);
        let thread_h = Handle(pi.hThread);

        if AssignProcessToJobObject(job.0, proc_h.0) == 0 {
            TerminateProcess(proc_h.0, 1);
            return Err("job assign failed".into());
        }
        if ResumeThread(thread_h.0) == u32::MAX {
            TerminateJobObject(job.0, 1);
            return Err("agy resume failed".into());
        }

        let mut out_file = out_r.into_file();
        let mut err_file = err_r.into_file();
        let out_t = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_file.by_ref().take(MAX_STDOUT as u64).read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });
        let err_t = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_file.by_ref().take(16 * 1024).read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });

        let deadline = Instant::now() + Duration::from_secs(TIMEOUT_SECS);
        let timed_out = loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break true;
            }
            let wait_ms = rem.as_millis().min(500) as u32;
            if WaitForSingleObject(proc_h.0, wait_ms) == WAIT_OBJECT_0 {
                break false;
            }
        };

        if timed_out {
            TerminateJobObject(job.0, 1);
            WaitForSingleObject(proc_h.0, 2000);
            let _ = out_t.join();
            let _ = err_t.join();
            return Err("agy timed out".into());
        }

        let mut exit_code: u32 = 1;
        GetExitCodeProcess(proc_h.0, &mut exit_code);
        // Ensure any helper child processes spawned by agy are cleaned up.
        TerminateJobObject(job.0, 0);

        let stdout = out_t.join().unwrap_or_default();
        let stderr = err_t.join().unwrap_or_default();
        Ok((stdout, stderr, exit_code))
    }
}
