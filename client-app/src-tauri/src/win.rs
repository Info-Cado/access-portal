//! What Remote Desktop reads before it connects, set for one private address
//! and removed again when the connection ends:
//!
//! - the Windows password, in Windows' credential store as `TERMSRV/<address>`
//!   (a "domain password": Windows uses it to sign in but never shows it);
//! - the host certificate's fingerprint (`CertHash`, SHA-256) under
//!   `HKCU\Software\Microsoft\Terminal Server Client\Servers\<address>`, which
//!   is what Remote Desktop stores when told "Don't ask me again" about a host.
//!
//! Every address this app uses starts with [`PREFIX`], so anything left behind
//! (the PC lost power mid-session) is found and removed at the next start.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, FILETIME};
use windows_sys::Win32::Security::Credentials::{
    CredDeleteW, CredEnumerateW, CredFree, CredWriteW, CREDENTIALW, CRED_PERSIST_SESSION, CRED_TYPE_DOMAIN_PASSWORD,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_BINARY, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST};

/// The private addresses used for connections: 127.77.x.y (all of 127.x.x.x is
/// this PC itself).
pub const PREFIX: &str = "127.77.";

const CLIENT_KEY: &str = r"Software\Microsoft\Terminal Server Client";

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: Windows hands out NUL-terminated strings.
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

/// Save the Windows password Remote Desktop uses for `address`, for this
/// Windows sign-in only.
pub fn save_credential(address: &str, username: &str, password: &str) -> Result<(), String> {
    let mut target = wide(&format!("TERMSRV/{address}"));
    let mut user = wide(username);
    let mut secret: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let cred = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_DOMAIN_PASSWORD,
        TargetName: target.as_mut_ptr(),
        Comment: std::ptr::null_mut(),
        LastWritten: FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
        CredentialBlobSize: secret.len() as u32,
        CredentialBlob: secret.as_mut_ptr(),
        Persist: CRED_PERSIST_SESSION,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: std::ptr::null_mut(),
        UserName: user.as_mut_ptr(),
    };
    // SAFETY: every pointer refers to a live buffer for the call's duration.
    let ok = unsafe { CredWriteW(&cred, 0) } != 0;
    secret.fill(0);
    if ok {
        Ok(())
    } else {
        Err(format!("Windows did not save the sign-in ({}).", std::io::Error::last_os_error()))
    }
}

pub fn delete_credential(address: &str) {
    let target = wide(&format!("TERMSRV/{address}"));
    // SAFETY: a NUL-terminated string.
    unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_DOMAIN_PASSWORD, 0) };
}

/// Make Remote Desktop trust the host certificate with this SHA-256
/// fingerprint for `address`.
pub fn trust_certificate(address: &str, fingerprint: &[u8; 32]) -> Result<(), String> {
    let path = wide(&format!(r"{CLIENT_KEY}\Servers\{address}"));
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: valid strings and out-pointer.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("Windows did not save the host's certificate ({status})."));
    }
    let name = wide("CertHash");
    // SAFETY: `key` is open; the data is 32 bytes.
    let status = unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_BINARY, fingerprint.as_ptr(), 32) };
    unsafe { RegCloseKey(key) };
    if status != ERROR_SUCCESS {
        return Err(format!("Windows did not save the host's certificate ({status})."));
    }
    Ok(())
}

/// Remove everything kept for `address`: its password, its trusted certificate
/// and its line in Remote Desktop's list of recent computers.
pub fn forget(address: &str) {
    delete_credential(address);
    let path = wide(&format!(r"{CLIENT_KEY}\Servers\{address}"));
    // SAFETY: a NUL-terminated string.
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) };
    let with_port = format!("{address}:");
    tidy_recent(|entry| entry == address || entry.starts_with(&with_port));
}

/// Remove whatever earlier runs left behind (all addresses under [`PREFIX`]).
pub fn forget_leftovers() {
    // Saved passwords.
    let filter = wide(&format!("TERMSRV/{PREFIX}*"));
    let mut count = 0u32;
    let mut list: *mut *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: Windows allocates `list`; freed with CredFree below.
    if unsafe { CredEnumerateW(filter.as_ptr(), 0, &mut count, &mut list) } != 0 {
        let mut targets = Vec::new();
        for i in 0..count as usize {
            // SAFETY: `list` holds `count` valid pointers.
            let cred = unsafe { &**list.add(i) };
            targets.push((from_wide(cred.TargetName), cred.Type));
        }
        unsafe { CredFree(list as *const _) };
        for (target, kind) in targets {
            let t = wide(&target);
            unsafe { CredDeleteW(t.as_ptr(), kind, 0) };
        }
    }
    // Trusted certificates.
    for name in subkeys(&format!(r"{CLIENT_KEY}\Servers")) {
        if name.starts_with(PREFIX) {
            let path = wide(&format!(r"{CLIENT_KEY}\Servers\{name}"));
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) };
        }
    }
    tidy_recent(|entry| entry.starts_with(PREFIX));
}

fn subkeys(path: &str) -> Vec<String> {
    let path = wide(path);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: valid string and out-pointer.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ, &mut key) } != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut names = Vec::new();
    for i in 0.. {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(key, i, buf.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
        };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    unsafe { RegCloseKey(key) };
    names
}

/// Remote Desktop's list of recent computers (`Default\MRU0`…`MRU9`), without
/// the entries `drop` matches, closed up so the list has no gaps.
fn tidy_recent(drop: impl Fn(&str) -> bool) {
    let path = wide(&format!(r"{CLIENT_KEY}\Default"));
    let mut key: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ | KEY_WRITE, &mut key) } != ERROR_SUCCESS {
        return;
    }
    let mut entries = Vec::new();
    for i in 0..10 {
        let name = wide(&format!("MRU{i}"));
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        let mut kind = 0u32;
        let status = unsafe { RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, buf.as_mut_ptr().cast(), &mut size) };
        if status == ERROR_SUCCESS && kind == REG_SZ {
            let text = String::from_utf16_lossy(&buf[..(size as usize / 2)]).trim_end_matches('\0').to_string();
            entries.push(text);
        }
    }
    if entries.iter().any(|e| drop(e)) {
        let kept: Vec<&String> = entries.iter().filter(|e| !drop(e)).collect();
        for i in 0..10 {
            let name = wide(&format!("MRU{i}"));
            match kept.get(i) {
                Some(entry) => {
                    let data = wide(entry);
                    unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
                }
                None => {
                    unsafe { RegDeleteValueW(key, name.as_ptr()) };
                }
            }
        }
    }
    unsafe { RegCloseKey(key) };
}

/// A plain Windows message, on top of other windows. Blocks until closed.
pub fn message(text: &str) {
    let text = wide(text);
    let title = wide("Access Portal");
    // SAFETY: NUL-terminated strings; no owner window.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND) };
}

/// The portal this program file was downloaded from, if the browser noted it
/// (Edge and Chrome record the download's address next to the file, in its
/// `Zone.Identifier` stream).
pub fn downloaded_from() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let text = std::fs::read_to_string(format!("{}:Zone.Identifier", exe.display())).ok()?;
    let url = text
        .lines()
        .find_map(|l| l.strip_prefix("HostUrl="))
        .filter(|u| u.contains("/client/download"))
        .or_else(|| text.lines().find_map(|l| l.strip_prefix("ReferrerUrl=")))?;
    let rest = url.trim().strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    (!authority.is_empty()).then(|| authority.to_string())
}
