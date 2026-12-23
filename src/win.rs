//! Small safe wrappers over the Windows calls the portal uses for accounts,
//! account settings (registry hives), sessions, processes and network
//! addresses. Each one takes and returns plain Rust values; the `unsafe` stays
//! in here. Before these, every step started PowerShell (about a second each).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use anyhow::{bail, Context, Result};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF, ERROR_LOGON_TYPE_NOT_GRANTED, ERROR_MEMBER_IN_ALIAS,
    ERROR_MORE_DATA, ERROR_NOT_ALL_ASSIGNED, ERROR_NO_MORE_ITEMS, ERROR_PASSWORD_EXPIRED, ERROR_PASSWORD_MUST_CHANGE, HANDLE,
    INVALID_HANDLE_VALUE, LUID,
};
use windows_sys::Win32::NetworkManagement::NetManagement as net;
use windows_sys::Win32::Security as sec;
use windows_sys::Win32::System::Registry as reg;

/// A NUL-terminated UTF-16 copy of `s`, for passing to Windows.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// A Windows string Windows handed us (may be null).
unsafe fn from_pwstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

/// A fixed-size UTF-16 buffer, up to its first NUL.
fn from_wide_buf(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Windows' own text for an error code ("Access is denied." ...).
pub fn error_text(code: u32) -> String {
    let text = std::io::Error::from_raw_os_error(code as i32).to_string();
    // "Access is denied. (os error 5)" reads better as "Access is denied (5)".
    match text.rsplit_once(" (os error") {
        Some((head, _)) => format!("{} ({code})", head.trim_end_matches('.')),
        None => text,
    }
}

// ---------------------------------------------------------------------------
// SIDs and the portal's own token
// ---------------------------------------------------------------------------

/// The text form ("S-1-5-21-...") of a binary SID.
unsafe fn sid_to_string(sid: sec::PSID) -> Option<String> {
    if sid.is_null() {
        return None;
    }
    let mut text: *mut u16 = null_mut();
    if sec::Authorization::ConvertSidToStringSidW(sid, &mut text) == 0 {
        return None;
    }
    let s = from_pwstr(text);
    LocalFree(text as *mut c_void);
    Some(s)
}

/// A binary SID made from its text form; freed on drop.
struct OwnedSid(sec::PSID);

impl OwnedSid {
    fn parse(text: &str) -> Result<Self> {
        let mut sid: sec::PSID = null_mut();
        let w = wide(text);
        if unsafe { sec::Authorization::ConvertStringSidToSidW(w.as_ptr(), &mut sid) } == 0 {
            bail!("bad SID {text}");
        }
        Ok(Self(sid))
    }
}

impl Drop for OwnedSid {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

/// BUILTIN\Administrators, found by SID so it works in every language.
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// The name of a SID's account or group on this computer ("Administrators",
/// "Administratoren", ...).
pub fn name_of_sid(text: &str) -> Result<String> {
    let sid = OwnedSid::parse(text)?;
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let (mut n, mut d) = (name.len() as u32, domain.len() as u32);
    let mut usage = 0;
    let ok = unsafe { sec::LookupAccountSidW(null(), sid.0, name.as_mut_ptr(), &mut n, domain.as_mut_ptr(), &mut d, &mut usage) };
    if ok == 0 {
        bail!("looking up {text}: {}", error_text(unsafe { GetLastError() }));
    }
    Ok(from_wide_buf(&name))
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// The SID of the account the portal runs as.
pub fn my_sid() -> Result<String> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), sec::TOKEN_QUERY, &mut token) == 0 {
            bail!("reading the portal's own account: {}", error_text(GetLastError()));
        }
        let token = OwnedHandle(token);
        let mut buf = vec![0u64; 64];
        let mut len = 0u32;
        if sec::GetTokenInformation(token.0, sec::TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) == 0 {
            bail!("reading the portal's own account: {}", error_text(GetLastError()));
        }
        let user = &*(buf.as_ptr() as *const sec::TOKEN_USER);
        sid_to_string(user.User.Sid).context("reading the portal's own account")
    }
}

/// Whether the portal runs with administrator rights (elevated).
pub fn is_elevated() -> bool {
    let Ok(admins) = OwnedSid::parse(ADMINISTRATORS_SID) else { return false };
    let mut member = 0;
    let ok = unsafe { sec::CheckTokenMembership(null_mut(), admins.0, &mut member) };
    ok != 0 && member != 0
}

// ---------------------------------------------------------------------------
// Local accounts and groups (netapi32)
// ---------------------------------------------------------------------------

/// A buffer netapi32 allocated; freed on drop.
struct NetBuf(*mut u8);

impl Drop for NetBuf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { net::NetApiBufferFree(self.0.cast()) };
        }
    }
}

/// One local account.
#[derive(Clone, Debug)]
pub struct UserInfo {
    /// The account name as Windows spells it.
    pub name: String,
    pub full_name: String,
    /// What Windows calls the description.
    pub comment: String,
    pub flags: u32,
    pub sid: String,
    /// Unix seconds; 0 when it never signed in.
    pub last_logon: u32,
}

impl UserInfo {
    pub fn enabled(&self) -> bool {
        self.flags & net::UF_ACCOUNTDISABLE == 0
    }
}

/// The names of every local account (normal accounts, as Get-LocalUser shows).
pub fn user_names() -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut resume = 0u32;
    loop {
        let mut buf: *mut u8 = null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        let rc = unsafe {
            net::NetUserEnum(null(), 0, net::FILTER_NORMAL_ACCOUNT, &mut buf, net::MAX_PREFERRED_LENGTH, &mut read, &mut total, &mut resume)
        };
        let buf = NetBuf(buf);
        if rc != 0 && rc != ERROR_MORE_DATA {
            bail!("listing the Windows accounts: {}", error_text(rc));
        }
        if !buf.0.is_null() {
            let items = unsafe { std::slice::from_raw_parts(buf.0 as *const net::USER_INFO_0, read as usize) };
            names.extend(items.iter().map(|u| unsafe { from_pwstr(u.usri0_name) }));
        }
        if rc != ERROR_MORE_DATA {
            return Ok(names);
        }
    }
}

/// One account by name (any case); `None` when there is no such account.
pub fn user_info(name: &str) -> Result<Option<UserInfo>> {
    let w = wide(name);
    let mut buf: *mut u8 = null_mut();
    let rc = unsafe { net::NetUserGetInfo(null(), w.as_ptr(), 4, &mut buf) };
    let buf = NetBuf(buf);
    if rc == net::NERR_UserNotFound {
        return Ok(None);
    }
    if rc != 0 {
        bail!("reading the Windows account {name}: {}", error_text(rc));
    }
    let u = unsafe { &*(buf.0 as *const net::USER_INFO_4) };
    unsafe {
        Ok(Some(UserInfo {
            name: from_pwstr(u.usri4_name),
            full_name: from_pwstr(u.usri4_full_name),
            comment: from_pwstr(u.usri4_comment),
            flags: u.usri4_flags,
            sid: sid_to_string(u.usri4_user_sid).context("reading an account's SID")?,
            last_logon: u.usri4_last_logon,
        }))
    }
}

/// Whether the account signs in with a Microsoft account (an "internet
/// identity"), which is what Get-LocalUser calls PrincipalSource MicrosoftAccount.
pub fn is_microsoft(name: &str) -> bool {
    let w = wide(name);
    let mut buf: *mut u8 = null_mut();
    let rc = unsafe { net::NetUserGetInfo(null(), w.as_ptr(), 24, &mut buf) };
    let buf = NetBuf(buf);
    rc == 0 && !buf.0.is_null() && unsafe { (*(buf.0 as *const net::USER_INFO_24)).usri24_internet_identity } != 0
}

/// A group's members as (SID, name); `None` when the group doesn't exist.
pub fn group_members(group: &str) -> Result<Option<Vec<(String, String)>>> {
    const ERROR_NO_SUCH_ALIAS: u32 = 1376;
    let w = wide(group);
    let mut members = Vec::new();
    let mut resume = 0usize;
    loop {
        let mut buf: *mut u8 = null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        let rc = unsafe {
            net::NetLocalGroupGetMembers(null(), w.as_ptr(), 1, &mut buf, net::MAX_PREFERRED_LENGTH, &mut read, &mut total, &mut resume)
        };
        let buf = NetBuf(buf);
        if rc == net::NERR_GroupNotFound || rc == ERROR_NO_SUCH_ALIAS {
            return Ok(None);
        }
        if rc != 0 && rc != ERROR_MORE_DATA {
            bail!("reading the members of {group}: {}", error_text(rc));
        }
        if !buf.0.is_null() {
            let items = unsafe { std::slice::from_raw_parts(buf.0 as *const net::LOCALGROUP_MEMBERS_INFO_1, read as usize) };
            for m in items {
                let sid = unsafe { sid_to_string(m.lgrmi1_sid) }.unwrap_or_default();
                members.push((sid, unsafe { from_pwstr(m.lgrmi1_name) }));
            }
        }
        if rc != ERROR_MORE_DATA {
            return Ok(Some(members));
        }
    }
}

/// The members of BUILTIN\Administrators (whatever its name in this language).
pub fn administrators() -> Result<Vec<(String, String)>> {
    let group = name_of_sid(ADMINISTRATORS_SID)?;
    Ok(group_members(&group)?.unwrap_or_default())
}

/// What a failed account change says, in plain words.
fn net_error(what: &str, rc: u32) -> anyhow::Error {
    match rc {
        net::NERR_PasswordTooShort => anyhow::anyhow!(
            "Windows refused the password: it doesn't meet this computer's password rules (length, complexity or history)."
        ),
        5 => anyhow::anyhow!("Windows refused to {what}: access is denied (the portal needs administrator rights)."),
        _ => anyhow::anyhow!("Windows could not {what}: {}", error_text(rc)),
    }
}

fn set_user_info(name: &str, level: u32, data: *const u8, what: &str) -> Result<()> {
    let w = wide(name);
    let mut parm = 0u32;
    let rc = unsafe { net::NetUserSetInfo(null(), w.as_ptr(), level, data, &mut parm) };
    if rc != 0 {
        return Err(net_error(what, rc));
    }
    Ok(())
}

pub fn set_full_name(name: &str, full_name: &str) -> Result<()> {
    let v = wide(full_name);
    let info = net::USER_INFO_1011 { usri1011_full_name: v.as_ptr() as *mut u16 };
    set_user_info(name, 1011, (&info as *const net::USER_INFO_1011).cast(), &format!("change the full name of {name}"))
}

pub fn set_comment(name: &str, comment: &str) -> Result<()> {
    let v = wide(comment);
    let info = net::USER_INFO_1007 { usri1007_comment: v.as_ptr() as *mut u16 };
    set_user_info(name, 1007, (&info as *const net::USER_INFO_1007).cast(), &format!("change the description of {name}"))
}

pub fn set_password(name: &str, password: &str) -> Result<()> {
    let v = wide(password);
    let info = net::USER_INFO_1003 { usri1003_password: v.as_ptr() as *mut u16 };
    set_user_info(name, 1003, (&info as *const net::USER_INFO_1003).cast(), &format!("change the password of {name}"))
}

pub fn set_enabled(name: &str, enabled: bool) -> Result<()> {
    let Some(user) = user_info(name)? else { bail!("There is no Windows account named {name} on this computer.") };
    let flags = if enabled { user.flags & !net::UF_ACCOUNTDISABLE } else { user.flags | net::UF_ACCOUNTDISABLE };
    // UF_SCRIPT must always be set when flags are written.
    let info = net::USER_INFO_1008 { usri1008_flags: flags | net::UF_SCRIPT };
    let what = if enabled { format!("turn {name} on") } else { format!("turn {name} off") };
    set_user_info(name, 1008, (&info as *const net::USER_INFO_1008).cast(), &what)
}

/// A new standard account: password never expires, the user can't change it,
/// the account never expires.
pub fn add_user(name: &str, password: &str, comment: &str) -> Result<()> {
    let (n, p, c) = (wide(name), wide(password), wide(comment));
    let info = net::USER_INFO_1 {
        usri1_name: n.as_ptr() as *mut u16,
        usri1_password: p.as_ptr() as *mut u16,
        usri1_password_age: 0,
        usri1_priv: net::USER_PRIV_USER,
        usri1_home_dir: null_mut(),
        usri1_comment: c.as_ptr() as *mut u16,
        usri1_flags: net::UF_SCRIPT | net::UF_NORMAL_ACCOUNT | net::UF_DONT_EXPIRE_PASSWD | net::UF_PASSWD_CANT_CHANGE,
        usri1_script_path: null_mut(),
    };
    let mut parm = 0u32;
    let rc = unsafe { net::NetUserAdd(null(), 1, (&info as *const net::USER_INFO_1).cast(), &mut parm) };
    match rc {
        0 => Ok(()),
        net::NERR_UserExists => bail!("A Windows account named {name} already exists on this computer."),
        _ => Err(net_error(&format!("create the account {name}"), rc)),
    }
}

pub fn add_to_group(group: &str, name: &str) -> Result<()> {
    let (g, n) = (wide(group), wide(name));
    let info = net::LOCALGROUP_MEMBERS_INFO_3 { lgrmi3_domainandname: n.as_ptr() as *mut u16 };
    let rc = unsafe { net::NetLocalGroupAddMembers(null(), g.as_ptr(), 3, (&info as *const net::LOCALGROUP_MEMBERS_INFO_3).cast(), 1) };
    if rc == 0 || rc == ERROR_MEMBER_IN_ALIAS {
        Ok(())
    } else {
        Err(net_error(&format!("add {name} to the group '{group}'"), rc))
    }
}

pub fn delete_user(name: &str) -> Result<()> {
    let w = wide(name);
    let rc = unsafe { net::NetUserDel(null(), w.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(net_error(&format!("delete the account {name}"), rc))
    }
}

/// Whether `password` is the account's password. A right password for an
/// account that may not sign in this way (or must change it) still counts.
pub fn check_password(name: &str, password: &str) -> bool {
    let (n, d, p) = (wide(name), wide("."), wide(password));
    let mut token: HANDLE = null_mut();
    let ok = unsafe {
        sec::LogonUserW(n.as_ptr(), d.as_ptr(), p.as_ptr(), sec::LOGON32_LOGON_NETWORK, sec::LOGON32_PROVIDER_DEFAULT, &mut token)
    };
    if ok != 0 {
        drop(OwnedHandle(token));
        return true;
    }
    matches!(unsafe { GetLastError() }, ERROR_LOGON_TYPE_NOT_GRANTED | ERROR_PASSWORD_MUST_CHANGE | ERROR_PASSWORD_EXPIRED)
}

// ---------------------------------------------------------------------------
// Profiles (userenv)
// ---------------------------------------------------------------------------

const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

/// Whether Windows has a profile entry for this SID (it signed in, or one was made).
pub fn has_profile(sid: &str) -> bool {
    profile_entry(sid).is_some()
}

/// The account's profile entry. After a sign-in with a temporary profile the
/// real one is under `<SID>.bak`, which Windows goes back to by itself.
fn profile_entry(sid: &str) -> Option<Key> {
    [format!(r"{PROFILE_LIST}\{sid}.bak"), format!(r"{PROFILE_LIST}\{sid}")]
        .iter()
        .find_map(|path| Key::open(reg::HKEY_LOCAL_MACHINE, path, false).ok()?)
}

/// The account's profile folder (C:\Users\name), from its profile entry.
pub fn profile_path(sid: &str) -> Option<PathBuf> {
    let raw = profile_entry(sid)?.get_string("ProfileImagePath")?;
    Some(PathBuf::from(expand_env(&raw)))
}

/// The SIDs of the people's accounts that have a profile here (every one that
/// ever signed in, work and domain accounts included).
pub fn profile_sids() -> Vec<String> {
    let Ok(Some(list)) = Key::open(reg::HKEY_LOCAL_MACHINE, PROFILE_LIST, false) else { return Vec::new() };
    let mut sids = Vec::new();
    // The end of the list is the only thing that stops this; one bad entry is skipped.
    for index in 0..100_000 {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let rc = unsafe { reg::RegEnumKeyExW(list.0, index, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc != 0 {
            tracing::warn!("reading a profile entry: {}", error_text(rc));
            continue;
        }
        let sid = String::from_utf16_lossy(&name[..len as usize]);
        if (sid.starts_with("S-1-5-21-") || sid.starts_with("S-1-12-1-")) && !sid.ends_with(".bak") {
            sids.push(sid);
        }
    }
    sids
}

/// Make the account's profile (folder and settings file) before its first
/// sign-in, so its settings can be prepared. Returns the folder.
pub fn create_profile(sid: &str, name: &str) -> Result<PathBuf> {
    let (s, n) = (wide(sid), wide(name));
    let mut path = [0u16; 260];
    let hr = unsafe { windows_sys::Win32::UI::Shell::CreateProfile(s.as_ptr(), n.as_ptr(), path.as_mut_ptr(), path.len() as u32) };
    if hr != 0 {
        bail!("Could not create the Windows profile for {name} (0x{:08X}).", hr as u32);
    }
    Ok(PathBuf::from(from_wide_buf(&path)))
}

/// Remove the account's profile: its folder and its profile entry.
pub fn delete_profile(sid: &str) -> std::result::Result<(), u32> {
    let s = wide(sid);
    if unsafe { windows_sys::Win32::UI::Shell::DeleteProfileW(s.as_ptr(), null(), null()) } != 0 {
        Ok(())
    } else {
        Err(unsafe { GetLastError() })
    }
}

pub fn expand_env(s: &str) -> String {
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    let src = wide(s);
    let mut buf = vec![0u16; 1024];
    loop {
        let n = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            return s.to_string();
        }
        if n <= buf.len() {
            return from_wide_buf(&buf);
        }
        buf.resize(n, 0);
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

pub use reg::{HKEY_LOCAL_MACHINE, HKEY_USERS};

/// An open registry key; closed on drop. One opened as a backup program opens
/// what is below it the same way (the second field).
pub struct Key(reg::HKEY, bool);

/// The account's settings are there and cannot be read, even as a backup program.
#[derive(Debug)]
pub struct Unreadable;

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the account's settings cannot be read")
    }
}

impl std::error::Error for Unreadable {}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe { reg::RegCloseKey(self.0) };
    }
}

impl Key {
    /// Open an existing key (`None` when it doesn't exist), for reading or for
    /// changing (`write`).
    pub fn open(parent: reg::HKEY, path: &str, write: bool) -> Result<Option<Key>> {
        let w = wide(path);
        let mut key: reg::HKEY = null_mut();
        let access = if write { reg::KEY_ALL_ACCESS } else { reg::KEY_READ };
        let rc = unsafe { reg::RegOpenKeyExW(parent, w.as_ptr(), 0, access, &mut key) };
        match rc {
            0 => Ok(Some(Key(key, false))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => bail!("opening the registry key {path}: {}", error_text(rc)),
        }
    }

    /// Open a key, creating it (and its parents) when missing.
    pub fn create(parent: reg::HKEY, path: &str) -> Result<Key> {
        let w = wide(path);
        let mut key: reg::HKEY = null_mut();
        let rc = unsafe {
            reg::RegCreateKeyExW(parent, w.as_ptr(), 0, null(), reg::REG_OPTION_NON_VOLATILE, reg::KEY_ALL_ACCESS, null(), &mut key, null_mut())
        };
        if rc != 0 {
            bail!("creating the registry key {path}: {}", error_text(rc));
        }
        Ok(Key(key, false))
    }

    pub fn open_sub(&self, path: &str, write: bool) -> Result<Option<Key>> {
        if self.1 {
            return self.open_as_backup(path);
        }
        Key::open(self.0, path, write)
    }

    /// Open a key below this one to read and change it, whatever its own list
    /// says (the account can take administrators off it). `None` when it is
    /// not there.
    pub fn open_as_backup(&self, path: &str) -> Result<Option<Key>> {
        Key::backup(self.0, path)
    }

    /// Read a key below this one: plainly, when that already works, and only
    /// with backup rights (shared with whatever this thread already holds,
    /// via [`BackupRestore::begin`]) when a plain read is refused. Never
    /// creates it: a race with the key's own deletion then looks like "not
    /// there", not "made anew".
    pub fn open_read_only_or_backup(&self, name: &str) -> Result<Option<Key>> {
        match Key::open(self.0, name, false) {
            ok @ Ok(_) => ok,
            Err(_) => self.open_as_backup(name),
        }
    }

    /// [`Key::open_as_backup`] below a key that is always there (HKEY_USERS).
    pub fn backup(parent: reg::HKEY, path: &str) -> Result<Option<Key>> {
        // Not to be read says that it is there.
        if matches!(Key::open(parent, path, false), Ok(None)) {
            return Ok(None);
        }
        let _rights = BackupRestore::begin()?;
        let w = wide(path);
        let mut key: reg::HKEY = null_mut();
        let rc = unsafe {
            reg::RegCreateKeyExW(parent, w.as_ptr(), 0, null(), reg::REG_OPTION_BACKUP_RESTORE, reg::KEY_ALL_ACCESS, null(), &mut key, null_mut())
        };
        if rc != 0 {
            bail!("opening the registry key {path}: {}", error_text(rc));
        }
        Ok(Some(Key(key, true)))
    }

    /// The names of the keys directly below this one.
    pub fn sub_key_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for index in 0..100_000 {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let rc = unsafe { reg::RegEnumKeyExW(self.0, index, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
            if rc != 0 {
                // Also ends it on any other error (e.g. the key was deleted
                // mid-walk): guessing wrong here would mean 100,000 failing
                // calls instead of stopping at the first one.
                break;
            }
            names.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        names
    }

    pub fn create_sub(&self, path: &str) -> Result<Key> {
        if !self.1 {
            return Key::create(self.0, path);
        }
        let _rights = BackupRestore::begin()?;
        let w = wide(path);
        let mut key: reg::HKEY = null_mut();
        let rc = unsafe {
            reg::RegCreateKeyExW(self.0, w.as_ptr(), 0, null(), reg::REG_OPTION_BACKUP_RESTORE, reg::KEY_ALL_ACCESS, null(), &mut key, null_mut())
        };
        if rc != 0 {
            bail!("creating the registry key {path}: {}", error_text(rc));
        }
        Ok(Key(key, true))
    }

    /// The key's owner and permission list (SDDL).
    pub fn rights(&self) -> Result<String> {
        let what = sec::OWNER_SECURITY_INFORMATION | sec::DACL_SECURITY_INFORMATION;
        let mut needed = 0u32;
        unsafe { reg::RegGetKeySecurity(self.0, what, null_mut(), &mut needed) };
        // u64s, so that the descriptor is aligned.
        let mut buffer = vec![0u64; needed as usize / 8 + 1];
        let rc = unsafe { reg::RegGetKeySecurity(self.0, what, buffer.as_mut_ptr().cast(), &mut needed) };
        if rc != 0 {
            bail!("reading the rights of a registry key: {}", error_text(rc));
        }
        // Already aligned (it came straight from RegGetKeySecurity); no copy needed.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), needed as usize) };
        sddl_from_descriptor(bytes).context("reading the rights of a registry key")
    }

    fn query(&self, name: &str) -> Option<(u32, Vec<u8>)> {
        let w = wide(name);
        let mut kind = 0u32;
        let mut len = 0u32;
        let rc = unsafe { reg::RegQueryValueExW(self.0, w.as_ptr(), null(), &mut kind, null_mut(), &mut len) };
        if rc != 0 {
            return None;
        }
        let mut data = vec![0u8; len as usize + 2];
        let mut len2 = len + 2;
        let rc = unsafe { reg::RegQueryValueExW(self.0, w.as_ptr(), null(), &mut kind, data.as_mut_ptr(), &mut len2) };
        if rc != 0 {
            return None;
        }
        data.truncate(len2 as usize);
        Some((kind, data))
    }

    /// A REG_DWORD value.
    pub fn get_dword(&self, name: &str) -> Option<u32> {
        match self.query(name)? {
            (reg::REG_DWORD, d) if d.len() >= 4 => Some(u32::from_le_bytes([d[0], d[1], d[2], d[3]])),
            _ => None,
        }
    }

    /// The names of the key's values.
    pub fn value_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for index in 0.. {
            let mut name = [0u16; 512];
            let mut len = name.len() as u32;
            let rc = unsafe {
                reg::RegEnumValueW(self.0, index, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut())
            };
            if rc != 0 {
                break;
            }
            names.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        names
    }

    /// A REG_BINARY value.
    pub fn get_binary(&self, name: &str) -> Option<Vec<u8>> {
        match self.query(name)? {
            (reg::REG_BINARY, data) => Some(data),
            _ => None,
        }
    }

    /// A REG_SZ or REG_EXPAND_SZ value, as stored (not expanded).
    pub fn get_string(&self, name: &str) -> Option<String> {
        match self.query(name)? {
            (reg::REG_SZ | reg::REG_EXPAND_SZ, d) => {
                let units: Vec<u16> = d.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                Some(from_wide_buf(&units))
            }
            _ => None,
        }
    }

    pub fn set_dword(&self, name: &str, value: u32) -> Result<()> {
        let w = wide(name);
        let bytes = value.to_le_bytes();
        let rc = unsafe { reg::RegSetValueExW(self.0, w.as_ptr(), 0, reg::REG_DWORD, bytes.as_ptr(), 4) };
        if rc != 0 {
            bail!("writing the registry value {name}: {}", error_text(rc));
        }
        Ok(())
    }

    pub fn set_string(&self, name: &str, value: &str) -> Result<()> {
        let w = wide(name);
        let v = wide(value);
        let rc = unsafe { reg::RegSetValueExW(self.0, w.as_ptr(), 0, reg::REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
        if rc != 0 {
            bail!("writing the registry value {name}: {}", error_text(rc));
        }
        Ok(())
    }

    /// Delete a value; one that isn't there is fine.
    pub fn delete_value(&self, name: &str) -> Result<()> {
        let w = wide(name);
        let rc = unsafe { reg::RegDeleteValueW(self.0, w.as_ptr()) };
        if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
            bail!("deleting the registry value {name}: {}", error_text(rc));
        }
        Ok(())
    }

    /// Delete a subkey and everything under it; one that isn't there is fine.
    pub fn delete_tree(&self, sub: &str) -> Result<()> {
        let w = wide(sub);
        let rc = unsafe { reg::RegDeleteTreeW(self.0, w.as_ptr()) };
        if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
            bail!("deleting the registry key {sub}: {}", error_text(rc));
        }
        if rc == 0 {
            // RegDeleteTree empties the key; remove the key itself too.
            let rc = unsafe { reg::RegDeleteKeyW(self.0, w.as_ptr()) };
            if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
                bail!("deleting the registry key {sub}: {}", error_text(rc));
            }
        }
        Ok(())
    }
}

/// The current thread acting with SeBackupPrivilege and SeRestorePrivilege
/// switched on: to load and unload another account's settings file, and to
/// read and change a backup folder's contents however their lists are written.
/// Only this thread gets them, and only until this is dropped.
pub struct BackupRestore(std::marker::PhantomData<*const ()>);

thread_local! {
    /// How many [`BackupRestore`] this thread holds: they end together, with
    /// the last one. Ending one would otherwise take the rights from the rest.
    static HOLDING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl BackupRestore {
    pub fn begin() -> Result<Self> {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
        if HOLDING.get() > 0 {
            HOLDING.set(HOLDING.get() + 1);
            return Ok(BackupRestore(std::marker::PhantomData));
        }
        unsafe {
            if sec::ImpersonateSelf(sec::SecurityImpersonation) == 0 {
                bail!("acting with backup rights: {}", error_text(GetLastError()));
            }
            let me = BackupRestore(std::marker::PhantomData); // reverts on any early return
            let mut token: HANDLE = null_mut();
            if OpenThreadToken(GetCurrentThread(), sec::TOKEN_ADJUST_PRIVILEGES | sec::TOKEN_QUERY, 1, &mut token) == 0 {
                bail!("acting with backup rights: {}", error_text(GetLastError()));
            }
            let token = OwnedHandle(token);
            for privilege in [sec::SE_BACKUP_NAME, sec::SE_RESTORE_NAME] {
                let mut luid = LUID { LowPart: 0, HighPart: 0 };
                if sec::LookupPrivilegeValueW(null(), privilege, &mut luid) == 0 {
                    bail!("acting with backup rights: {}", error_text(GetLastError()));
                }
                let tp = sec::TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [sec::LUID_AND_ATTRIBUTES { Luid: luid, Attributes: sec::SE_PRIVILEGE_ENABLED }],
                };
                let ok = sec::AdjustTokenPrivileges(token.0, 0, &tp, 0, null_mut(), null_mut());
                let err = GetLastError();
                if ok == 0 || err == ERROR_NOT_ALL_ASSIGNED {
                    bail!("The portal lacks the backup and restore rights.");
                }
            }
            HOLDING.set(1);
            Ok(me)
        }
    }
}

/// Switch the two privileges off for this test program: a remote sign-in has
/// them on, the portal does not, so a test must not lean on them.
#[cfg(test)]
pub fn drop_backup_rights() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token: HANDLE = null_mut();
        assert!(OpenProcessToken(GetCurrentProcess(), sec::TOKEN_ADJUST_PRIVILEGES, &mut token) != 0);
        let token = OwnedHandle(token);
        for privilege in [sec::SE_BACKUP_NAME, sec::SE_RESTORE_NAME] {
            let mut luid = LUID { LowPart: 0, HighPart: 0 };
            assert!(sec::LookupPrivilegeValueW(null(), privilege, &mut luid) != 0);
            let tp = sec::TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [sec::LUID_AND_ATTRIBUTES { Luid: luid, Attributes: 0 }] };
            sec::AdjustTokenPrivileges(token.0, 0, &tp, 0, null_mut(), null_mut());
        }
    }
}

impl Drop for BackupRestore {
    fn drop(&mut self) {
        let held = HOLDING.get().saturating_sub(1);
        HOLDING.set(held);
        if held == 0 {
            unsafe { sec::RevertToSelf() };
        }
    }
}

/// An account's own settings (its HKEY_CURRENT_USER): already open under
/// HKEY_USERS\<SID> while it is signed in, otherwise its NTUSER.DAT is loaded
/// under a temporary name and unloaded again on drop.
pub struct Hive {
    root: Option<Key>,
    temp: Option<Vec<u16>>,
    _rights: Option<BackupRestore>,
}

impl Hive {
    /// `None` when the settings file can't be opened, [`Unreadable`] when it
    /// is open and its top key is not to be read. Everything is opened as a
    /// backup program does: the account can take administrators off its keys.
    pub fn open(sid: &str, profile_dir: &Path) -> Result<Option<Hive>> {
        if let Some(root) = Key::backup(HKEY_USERS, sid).context(Unreadable)? {
            return Ok(Some(Hive { root: Some(root), temp: None, _rights: None }));
        }
        let rights = BackupRestore::begin()?;
        let temp = format!("{LOADED}{}_{sid}", run_token());
        guard_hives();
        // Left loaded by a run that stopped half way: use it, unload it after.
        if matches!(Key::open(HKEY_USERS, &temp, false), Ok(None)) {
            let (t, f) = (wide(&temp), wide_path(&profile_dir.join("NTUSER.DAT")));
            let rc = unsafe { reg::RegLoadKeyW(HKEY_USERS, t.as_ptr(), f.as_ptr()) };
            if rc != 0 {
                tracing::warn!("loading {}: {}", profile_dir.join("NTUSER.DAT").display(), error_text(rc));
                return Ok(None);
            }
        }
        let mut hive = Hive { root: None, temp: Some(wide(&temp)), _rights: Some(rights) };
        hive.root = Key::backup(HKEY_USERS, &temp).context(Unreadable)?;
        if hive.root.is_none() {
            return Ok(None);
        }
        Ok(Some(hive))
    }

    pub fn root(&self) -> &Key {
        self.root.as_ref().expect("hive is open")
    }
}

impl Drop for Hive {
    fn drop(&mut self) {
        // Every handle into the hive must be closed before it can be unloaded.
        self.root.take();
        if let Some(temp) = self.temp.take() {
            for attempt in 0..5 {
                let rc = unsafe { reg::RegUnLoadKeyW(HKEY_USERS, temp.as_ptr()) };
                if rc == 0 {
                    return;
                }
                if attempt == 4 {
                    tracing::warn!("could not unload {}: {}", String::from_utf16_lossy(&temp[..temp.len() - 1]), error_text(rc));
                }
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }
    }
}

// A settings file the portal has loaded stays loaded when the portal stops
// without closing it, and Windows then signs that account in with a temporary
// profile. So a small second process waits for this one to end and unloads
// what it left, and each start unloads all there is. (The kind of loading that
// ends by itself with the process needs the same rights on every key of the
// file, which an account's settings do not have.)

/// The names the portal loads settings files under start with this.
const LOADED: &str = "ap_";

/// What this run's own names start with after [`LOADED`], so that its guard
/// never touches what a later portal loads.
fn run_token() -> &'static str {
    static TOKEN: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        format!("{}-{}", std::process::id(), started.as_millis())
    });
    &TOKEN
}

/// Unload every settings file a portal left loaded. Returns how many.
pub fn unload_left_over_hives() -> usize {
    let mut names = Vec::new();
    for index in 0..100_000 {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let rc = unsafe { reg::RegEnumKeyExW(HKEY_USERS, index, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        let name = String::from_utf16_lossy(&name[..len as usize]);
        if rc == 0 && name.starts_with(LOADED) {
            names.push(name);
        }
    }
    let Ok(_rights) = BackupRestore::begin() else { return 0 };
    names.iter().filter(|name| unsafe { reg::RegUnLoadKeyW(HKEY_USERS, wide(name).as_ptr()) } == 0).count()
}

/// Start the process that unloads what this one leaves loaded, once. It reads
/// a pipe from the portal, which ends when the portal does, however it does.
fn guard_hives() {
    use std::os::windows::process::CommandExt;
    static GUARD: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);
    let mut guard = GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None))) {
        return;
    }
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32");
    // Programs by their full names: nothing is looked for elsewhere.
    let tool = |name: &str| system.join(name).display().to_string();
    let script = format!(
        "{find} \"^\" >nul & for /f \"delims=\" %k in ('{reg} query HKU ^| {find} /l /c:\"{LOADED}{token}_\"') do {reg} unload \"%k\"",
        find = tool("findstr.exe"),
        reg = tool("reg.exe"),
        token = run_token(),
    );
    let child = std::process::Command::new(tool("cmd.exe"))
        .raw_arg(format!("/d /s /c \"{script}\""))
        .current_dir(&system)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn();
    match child {
        // The pipe stays open inside the kept child, and nothing is written.
        Ok(child) => *guard = Some(child),
        Err(e) => tracing::warn!("starting the guard for loaded settings files: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Sessions (wtsapi32)
// ---------------------------------------------------------------------------

/// A signed-in Windows session.
#[derive(Clone, Debug)]
pub struct Session {
    pub id: u32,
    pub user: String,
    /// WTS_CONNECTSTATE_CLASS: 0 active, 4 disconnected, ...
    pub state: u32,
    pub disconnected_secs: u64,
    /// When it signed in (a Windows file time; 0 when Windows does not say).
    pub logon_time: i64,
}

/// Now, as Windows counts time.
pub fn now_filetime() -> i64 {
    let since_1970 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() / 100).unwrap_or(0);
    since_1970 as i64 + 116_444_736_000_000_000
}

/// Every session with a signed-in user.
pub fn sessions() -> Vec<Session> {
    use windows_sys::Win32::System::RemoteDesktop as wts;
    let mut list = Vec::new();
    unsafe {
        let mut p: *mut wts::WTS_SESSION_INFOW = null_mut();
        let mut count = 0u32;
        if wts::WTSEnumerateSessionsW(null_mut(), 0, 1, &mut p, &mut count) == 0 {
            tracing::warn!("listing Windows sessions: {}", error_text(GetLastError()));
            return list;
        }
        for s in std::slice::from_raw_parts(p, count as usize) {
            let mut buf: *mut u16 = null_mut();
            let mut len = 0u32;
            if wts::WTSQuerySessionInformationW(null_mut(), s.SessionId, wts::WTSSessionInfo, &mut buf, &mut len) == 0 || buf.is_null() {
                continue;
            }
            let info = std::ptr::read_unaligned(buf as *const wts::WTSINFOW);
            wts::WTSFreeMemory(buf.cast());
            let user = from_wide_buf(&info.UserName);
            if user.is_empty() {
                continue;
            }
            let state = s.State as u32;
            let disconnected_secs = if state == 4 && info.DisconnectTime > 0 {
                ((info.CurrentTime - info.DisconnectTime) / 10_000_000).max(0) as u64
            } else {
                0
            };
            list.push(Session { id: s.SessionId, user, state, disconnected_secs, logon_time: info.LogonTime });
        }
        wts::WTSFreeMemory(p.cast());
    }
    list
}

/// Take whoever is looking at a session off it; the session itself stays.
pub fn disconnect(id: u32) {
    unsafe { windows_sys::Win32::System::RemoteDesktop::WTSDisconnectSession(null_mut(), id, 1) };
}

/// Sign a session out; with `wait`, return once it has ended.
pub fn log_off(id: u32, wait: bool) -> bool {
    unsafe { windows_sys::Win32::System::RemoteDesktop::WTSLogoffSession(null_mut(), id, i32::from(wait)) != 0 }
}

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------

/// Every running process: (process id, program file name).
pub fn processes() -> Vec<(u32, String)> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp as th;
    let mut list = Vec::new();
    unsafe {
        let snap = OwnedHandle(th::CreateToolhelp32Snapshot(th::TH32CS_SNAPPROCESS, 0));
        if snap.0 == INVALID_HANDLE_VALUE {
            return list;
        }
        let mut entry: th::PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<th::PROCESSENTRY32W>() as u32;
        let mut ok = th::Process32FirstW(snap.0, &mut entry);
        while ok != 0 {
            list.push((entry.th32ProcessID, from_wide_buf(&entry.szExeFile)));
            ok = th::Process32NextW(snap.0, &mut entry);
        }
    }
    list
}

/// The session a process runs in.
pub fn session_of(pid: u32) -> Option<u32> {
    let mut id = 0u32;
    (unsafe { windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(pid, &mut id) } != 0).then_some(id)
}

/// A process's command line (`None` when it can't be read).
pub fn command_line(pid: u32) -> Option<String> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    unsafe {
        let process = OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
        if process.0.is_null() {
            return None;
        }
        let mut buf = vec![0u64; 512];
        let mut len = 0u32;
        let mut status = NtQueryInformationProcess(process.0, ProcessCommandLineInformation, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len);
        if status < 0 && len as usize > buf.len() * 8 {
            buf = vec![0u64; (len as usize).div_ceil(8)];
            status = NtQueryInformationProcess(process.0, ProcessCommandLineInformation, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len);
        }
        if status < 0 {
            return None;
        }
        let s = &*(buf.as_ptr() as *const UnicodeString);
        if s.buffer.is_null() {
            return Some(String::new());
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(s.buffer, s.length as usize / 2)))
    }
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// Whether a file or folder has an empty permission list (nobody may open it).
/// `None` when its permissions can't be read.
pub fn has_empty_dacl(path: &Path) -> Option<bool> {
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    let w = wide_path(path);
    let mut dacl: *mut sec::ACL = null_mut();
    let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
    let rc = unsafe {
        GetNamedSecurityInfoW(w.as_ptr(), SE_FILE_OBJECT, sec::DACL_SECURITY_INFORMATION, null_mut(), null_mut(), &mut dacl, null_mut(), &mut sd)
    };
    if rc != 0 {
        return None;
    }
    let empty = !dacl.is_null() && unsafe { (*dacl).AceCount } == 0;
    unsafe { LocalFree(sd) };
    Some(empty)
}

/// Who may change and who may run a file or folder.
#[derive(Debug, PartialEq, Eq)]
pub struct Access {
    /// Owned by Administrators or SYSTEM, and nobody else may write to it,
    /// delete it or change its permissions.
    pub admins_only: bool,
    /// Ordinary users may read and run it, and no entry denies anything.
    pub users_run: bool,
}

/// Read [`Access`]; `None` when the permissions can't be read.
pub fn access(path: &Path) -> Option<Access> {
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    const ADMINS: [&str; 2] = ["S-1-5-32-544", "S-1-5-18"];
    const USERS: &str = "S-1-5-32-545";
    // Write data, append, write attributes (both kinds), delete child, delete,
    // change permissions, take ownership, generic write and all.
    const WRITES: u32 = 0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x4000_0000 | 0x1000_0000;
    const READ_AND_RUN: u32 = 0x1 | 0x20;
    let w = wide_path(path);
    let mut owner: sec::PSID = null_mut();
    let mut dacl: *mut sec::ACL = null_mut();
    let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
    let what = sec::OWNER_SECURITY_INFORMATION | sec::DACL_SECURITY_INFORMATION;
    let rc = unsafe { GetNamedSecurityInfoW(w.as_ptr(), SE_FILE_OBJECT, what, &mut owner, null_mut(), &mut dacl, null_mut(), &mut sd) };
    if rc != 0 {
        return None;
    }
    let owned = unsafe { sid_to_string(owner) }.is_some_and(|o| ADMINS.contains(&o.as_str()));
    // No list at all means everyone may do everything.
    let mut admins_only = owned && !dacl.is_null();
    let (mut users_run, mut denied) = (false, false);
    let count = if dacl.is_null() { 0 } else { unsafe { (*dacl).AceCount } };
    for i in 0..u32::from(count) {
        let mut ace: *mut c_void = null_mut();
        if unsafe { sec::GetAce(dacl, i, &mut ace) } == 0 || ace.is_null() {
            unsafe { LocalFree(sd) };
            return None;
        }
        let header = unsafe { &*(ace as *const sec::ACE_HEADER) };
        // An entry only for what is created inside does not apply here.
        if header.AceFlags & sec::INHERIT_ONLY_ACE as u8 != 0 {
            continue;
        }
        match header.AceType {
            0 => {
                let allowed = unsafe { &*(ace as *const sec::ACCESS_ALLOWED_ACE) };
                let sid = unsafe { sid_to_string(std::ptr::addr_of!(allowed.SidStart) as sec::PSID) }.unwrap_or_default();
                if allowed.Mask & WRITES != 0 && !ADMINS.contains(&sid.as_str()) {
                    admins_only = false;
                }
                users_run |= sid == USERS && allowed.Mask & READ_AND_RUN == READ_AND_RUN;
            }
            1 => denied = true,
            // A kind of entry the portal never sets: not trusted.
            _ => admins_only = false,
        }
    }
    unsafe { LocalFree(sd) };
    Some(Access { admins_only, users_run: users_run && !denied })
}

/// Make Administrators the owner of a file or folder and replace its whole
/// permission list with a protected one: Administrators and SYSTEM full
/// control, Users read and run, nothing else and nothing inherited.
pub fn protect(path: &Path) -> Result<()> {
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    // What is created inside a folder gets the same list.
    let flags = if path.is_dir() { "OICI" } else { "" };
    let sddl = wide(&format!("O:BAD:P(A;{flags};FA;;;BA)(A;{flags};FA;;;SY)(A;{flags};0x1200a9;;;BU)"));
    let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) } == 0 {
        bail!("Could not build the permissions for {}.", path.display());
    }
    let mut owner: sec::PSID = null_mut();
    let mut dacl: *mut sec::ACL = null_mut();
    let (mut present, mut defaulted) = (0, 0);
    let read = unsafe {
        sec::GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) != 0
            && sec::GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) != 0
    };
    let what = sec::OWNER_SECURITY_INFORMATION | sec::DACL_SECURITY_INFORMATION | sec::PROTECTED_DACL_SECURITY_INFORMATION;
    let rc = if read {
        let w = wide_path(path);
        unsafe { SetNamedSecurityInfoW(w.as_ptr(), SE_FILE_OBJECT, what, owner, null_mut(), dacl, null()) }
    } else {
        1
    };
    unsafe { LocalFree(sd) };
    if rc != 0 {
        bail!("Could not set the permissions of {} (error {rc}).", path.display());
    }
    Ok(())
}

/// Move `name` in `folder` out of the way, whatever it is (a file, a folder or
/// a link), to a free name in the same folder; nothing is deleted or written
/// over. `None` when there is nothing there. It is renamed through a handle on
/// the object itself, so a link is moved, never what it points at, and putting
/// something else there meanwhile changes nothing about what is moved.
pub fn move_aside(folder: &Path, name: &str) -> Result<Option<PathBuf>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem as fs;
    const REPARSE: u32 = 0x400;
    let from = folder.join(name);
    // Whatever permissions the account has put on it.
    let _rights = BackupRestore::begin()?;
    let meta = std::fs::symlink_metadata(folder).with_context(|| format!("looking at {}", folder.display()))?;
    if !meta.is_dir() || meta.file_attributes() & REPARSE != 0 {
        bail!("{} is not an ordinary folder.", folder.display());
    }
    let cannot = || format!("{} cannot be moved away", from.display());
    let item = match std::fs::OpenOptions::new()
        .access_mode(fs::DELETE)
        .share_mode(fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE)
        .custom_flags(fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&from)
    {
        Ok(item) => item,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(cannot),
    };
    for n in 1..1000 {
        let to = folder.join(format!("{name}.removed-{n}"));
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        let path = wide_path(&to);
        let bytes = (path.len() - 1) * 2;
        let size = std::mem::size_of::<fs::FILE_RENAME_INFO>() + bytes;
        // u64s, so that the structure is aligned.
        let mut buffer = vec![0u64; size / 8 + 1];
        let info = buffer.as_mut_ptr().cast::<fs::FILE_RENAME_INFO>();
        // Zeroed: no replacing, no root folder.
        unsafe {
            (*info).FileNameLength = bytes as u32;
            std::ptr::copy_nonoverlapping(path.as_ptr(), std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(), path.len());
        }
        let ok = unsafe { fs::SetFileInformationByHandle(item.as_raw_handle(), fs::FileRenameInfo, info.cast(), size as u32) };
        if ok != 0 {
            drop(item);
            // Something put there again meanwhile would be used by the sign-in.
            return match std::fs::symlink_metadata(&from) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(to)),
                _ => Err(anyhow::anyhow!("{} was put there again.", from.display())),
            };
        }
        let error = unsafe { GetLastError() };
        if std::fs::symlink_metadata(&to).is_err() {
            bail!("{} ({}).", cannot(), error_text(error));
        }
    }
    bail!("{}: no free name.", cannot())
}

/// What putting rights back found. An error instead means it could not look.
#[derive(Debug, PartialEq, Eq)]
pub enum Repair {
    Fine,
    Done,
    /// Something was wrong and is still wrong.
    Stuck(String),
}

/// An object opened for its permissions: itself, not what a link points at.
fn open_rights(path: &Path, access: u32) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem as fs;
    const READ_CONTROL: u32 = 0x0002_0000;
    std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | fs::FILE_READ_ATTRIBUTES | access)
        .share_mode(fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE)
        .custom_flags(fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// The owner and permission list (SDDL) of an open object.
fn sddl_of(item: &std::fs::File) -> Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Security::Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, SDDL_REVISION_1};
    let what = sec::OWNER_SECURITY_INFORMATION | sec::DACL_SECURITY_INFORMATION;
    let handle = item.as_raw_handle();
    let mut needed = 0u32;
    unsafe { sec::GetKernelObjectSecurity(handle, what, null_mut(), 0, &mut needed) };
    // u64s, so that the descriptor is aligned.
    let mut buffer = vec![0u64; needed as usize / 8 + 1];
    if unsafe { sec::GetKernelObjectSecurity(handle, what, buffer.as_mut_ptr().cast(), needed, &mut needed) } == 0 {
        bail!("{}", error_text(unsafe { GetLastError() }));
    }
    let mut text: *mut u16 = null_mut();
    if unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(buffer.as_mut_ptr().cast(), SDDL_REVISION_1, what, &mut text, null_mut()) } == 0 {
        bail!("{}", error_text(unsafe { GetLastError() }));
    }
    let sddl = unsafe { from_pwstr(text) };
    unsafe { LocalFree(text.cast()) };
    Ok(sddl)
}

/// Validate a raw, self-relative security descriptor (such as a task's own
/// `SD` registry value, or bytes already read with [`RegGetKeySecurity`])
/// and convert it to its owner-and-DACL SDDL text. The bytes are copied into
/// a `u64` buffer first, so the descriptor is aligned whatever the caller's
/// own buffer was.
///
/// [`RegGetKeySecurity`]: windows_sys::Win32::System::Registry::RegGetKeySecurity
fn sddl_from_descriptor(bytes: &[u8]) -> Result<String> {
    use windows_sys::Win32::Security::Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, SDDL_REVISION_1};
    // A self-relative descriptor's fixed header alone is this big; shorter
    // means corrupt or truncated, and IsValidSecurityDescriptor must never be
    // asked to read past the end of a buffer this small.
    const SECURITY_DESCRIPTOR_MIN_LENGTH: usize = 20;
    if bytes.len() < SECURITY_DESCRIPTOR_MIN_LENGTH {
        bail!("not a valid security descriptor: only {} bytes", bytes.len());
    }
    let mut buffer = vec![0u64; bytes.len() / 8 + 1];
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.as_mut_ptr().cast(), bytes.len()) };
    let descriptor: *mut c_void = buffer.as_mut_ptr().cast();
    if unsafe { sec::IsValidSecurityDescriptor(descriptor) } == 0 {
        bail!("not a valid security descriptor");
    }
    let what = sec::OWNER_SECURITY_INFORMATION | sec::DACL_SECURITY_INFORMATION;
    let mut text: *mut u16 = null_mut();
    if unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, SDDL_REVISION_1, what, &mut text, null_mut()) } == 0 {
        bail!("converting a security descriptor: {}", error_text(unsafe { GetLastError() }));
    }
    let sddl = unsafe { from_pwstr(text) };
    unsafe { LocalFree(text.cast()) };
    Ok(sddl)
}

/// A scheduled task's own rights (SDDL), as it recorded them for itself in
/// the `"SD"` value of its TaskCache registry entry — not the entry's own
/// key rights, which are always SYSTEM's and say nothing about who made the
/// task. `path` is `\Folder\Name`, the same as [`Key::sub_key_names`] builds
/// it. `None` when the entry, or a valid `"SD"` value on it, is not there.
pub fn task_own_rights(path: &str) -> Option<String> {
    const TREE: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Schedule\TaskCache\Tree";
    let key = Key::backup(HKEY_LOCAL_MACHINE, &format!("{TREE}{path}")).ok().flatten()?;
    sddl_from_descriptor(&key.get_binary("SD")?).ok()
}

/// The rights of a file or folder (SDDL) and whether it is a read-only file,
/// read the way a backup program reads; `None` when it is not there. Nothing is
/// changed.
pub fn security_of(path: &Path) -> Result<Option<(String, bool)>> {
    use std::os::windows::fs::MetadataExt;
    let _rights = BackupRestore::begin()?;
    let cannot = || format!("reading the rights of {}", path.display());
    let item = match open_rights(path, 0) {
        Ok(item) => item,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(cannot),
    };
    let meta = item.metadata().with_context(cannot)?;
    let read_only = !meta.is_dir() && meta.file_attributes() & 0x1 != 0;
    Ok(Some((sddl_of(&item).with_context(cannot)?, read_only)))
}

/// The text of a file, read the way a backup program reads. Task files are
/// UTF-16.
pub fn read_as_backup(path: &Path) -> Result<String> {
    use std::io::Read;
    let _rights = BackupRestore::begin()?;
    let cannot = || format!("reading {}", path.display());
    let mut bytes = Vec::new();
    open_rights(path, 0x1).with_context(cannot)?.take(1 << 20).read_to_end(&mut bytes).with_context(cannot)?;
    Ok(match bytes.strip_prefix(&[0xFF, 0xFE]) {
        Some(wide) => String::from_utf16_lossy(&wide.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
        None => String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// Where an open object really is.
fn handle_path(item: &std::fs::File) -> Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem as fs;
    let mut buffer = vec![0u16; 32_768];
    let n = unsafe { fs::GetFinalPathNameByHandleW(item.as_raw_handle(), buffer.as_mut_ptr(), buffer.len() as u32, 0) };
    if n == 0 || n as usize >= buffer.len() {
        bail!("{}", error_text(unsafe { GetLastError() }));
    }
    Ok(String::from_utf16_lossy(&buffer[..n as usize]))
}

/// Give SYSTEM, Administrators and the account `sid` their rights on `relative` in the profile
/// folder again, and take "read only" off a file. Only the very object Windows
/// uses is changed: a link, a junction on the way or a file with a second name
/// could lead these rights anywhere on the computer, so they are left alone.
pub fn repair_access(profile: &Path, relative: &str, sid: &str) -> Result<Repair> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Storage::FileSystem as fs;
    const WRITE_DAC: u32 = 0x0004_0000;
    const REPARSE: u32 = 0x400;
    const READONLY: u32 = 0x1;
    let _rights = BackupRestore::begin()?;
    let path = if relative.is_empty() { profile.to_path_buf() } else { profile.join(relative) };
    let cannot = || format!("putting the rights of {} back", path.display());
    let item = match open_rights(&path, WRITE_DAC | fs::FILE_WRITE_ATTRIBUTES) {
        Ok(item) => item,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Repair::Fine),
        Err(e) => return Err(e).with_context(cannot),
    };
    let meta = item.metadata().with_context(cannot)?;
    let sddl = sddl_of(&item).with_context(cannot)?;
    let read_only = !meta.is_dir() && meta.file_attributes() & READONLY != 0;
    let after = crate::host::repaired_rights(&sddl, sid, meta.is_dir());
    if !read_only && after.is_none() {
        return Ok(Repair::Fine);
    }
    let handle = item.as_raw_handle();
    let mut facts: fs::BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { fs::GetFileInformationByHandle(handle, &mut facts) } == 0 {
        bail!("{}: {}", cannot(), error_text(unsafe { GetLastError() }));
    }
    let root = open_rights(profile, 0).with_context(cannot)?;
    let mut expected = handle_path(&root).with_context(cannot)?;
    if !relative.is_empty() {
        expected = format!(r"{expected}\{relative}");
    }
    if meta.file_attributes() & REPARSE != 0
        || (!meta.is_dir() && facts.nNumberOfLinks != 1)
        || !handle_path(&item).with_context(cannot)?.eq_ignore_ascii_case(&expected)
    {
        return Ok(Repair::Stuck(format!("{} is not the file Windows uses (a link), so it was left alone.", path.display())));
    }
    if read_only {
        // Zeroed times are left as they are.
        let mut basic: fs::FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        basic.FileAttributes = (meta.file_attributes() & !READONLY) | fs::FILE_ATTRIBUTE_ARCHIVE;
        let size = std::mem::size_of_val(&basic) as u32;
        if unsafe { fs::SetFileInformationByHandle(handle, fs::FileBasicInfo, std::ptr::addr_of!(basic).cast(), size) } == 0 {
            return Ok(Repair::Stuck(format!("{}: {}", cannot(), error_text(unsafe { GetLastError() }))));
        }
    }
    let Some(after) = after else { return Ok(Repair::Done) };
    let after = wide(&after);
    let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(after.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) } == 0 {
        return Ok(Repair::Stuck(cannot()));
    }
    let ok = unsafe { sec::SetKernelObjectSecurity(handle, sec::DACL_SECURITY_INFORMATION, sd) };
    let error = unsafe { GetLastError() };
    unsafe { LocalFree(sd) };
    Ok(if ok == 0 { Repair::Stuck(format!("{}: {}", cannot(), error_text(error))) } else { Repair::Done })
}

/// The SID an account name stands for, however it is written.
pub fn sid_of(name: &str) -> Option<String> {
    let w = wide(name);
    let mut sid = [0u64; 16];
    let mut domain = [0u16; 256];
    let (mut n, mut d) = (std::mem::size_of_val(&sid) as u32, domain.len() as u32);
    let mut usage = 0;
    let ok = unsafe { sec::LookupAccountNameW(null(), w.as_ptr(), sid.as_mut_ptr().cast(), &mut n, domain.as_mut_ptr(), &mut d, &mut usage) };
    if ok == 0 {
        return None;
    }
    unsafe { sid_to_string(sid.as_mut_ptr().cast()) }
}

/// A folder's own permission list, as far as the portal cares about it.
pub struct FolderAccess {
    /// It no longer takes permissions from its parent folder.
    pub protected: bool,
    /// SIDs given full control of the folder and everything inside it by an
    /// entry set on the folder itself (not inherited).
    pub full: Vec<String>,
}

/// Read [`FolderAccess`] for a folder; `None` when its permissions can't be read.
pub fn folder_access(path: &Path) -> Option<FolderAccess> {
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const GENERIC_ALL: u32 = 0x1000_0000;
    let w = wide_path(path);
    let mut dacl: *mut sec::ACL = null_mut();
    let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
    let rc = unsafe {
        GetNamedSecurityInfoW(w.as_ptr(), SE_FILE_OBJECT, sec::DACL_SECURITY_INFORMATION, null_mut(), null_mut(), &mut dacl, null_mut(), &mut sd)
    };
    if rc != 0 {
        return None;
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    let protected = unsafe { sec::GetSecurityDescriptorControl(sd, &mut control, &mut revision) } != 0
        && control & sec::SE_DACL_PROTECTED != 0;
    let mut full = Vec::new();
    let count = if dacl.is_null() { 0 } else { unsafe { (*dacl).AceCount } };
    let inherit = (sec::OBJECT_INHERIT_ACE | sec::CONTAINER_INHERIT_ACE) as u8;
    for i in 0..u32::from(count) {
        let mut ace: *mut c_void = null_mut();
        if unsafe { sec::GetAce(dacl, i, &mut ace) } == 0 || ace.is_null() {
            continue;
        }
        let header = unsafe { &*(ace as *const sec::ACE_HEADER) };
        let flags = header.AceFlags;
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE
            || flags & sec::INHERITED_ACE as u8 != 0
            || flags & sec::INHERIT_ONLY_ACE as u8 != 0
            || flags & inherit != inherit
        {
            continue;
        }
        let allowed = unsafe { &*(ace as *const sec::ACCESS_ALLOWED_ACE) };
        if allowed.Mask & FILE_ALL_ACCESS != FILE_ALL_ACCESS && allowed.Mask & GENERIC_ALL == 0 {
            continue;
        }
        let sid = std::ptr::addr_of!(allowed.SidStart) as sec::PSID;
        if let Some(text) = unsafe { sid_to_string(sid) } {
            full.push(text);
        }
    }
    unsafe { LocalFree(sd) };
    Some(FolderAccess { protected, full })
}

/// A file or folder's permission list, or owner, read through a handle so that
/// [`BackupRestore`] reaches it however the list is written.
fn read_security(path: &Path, what: u32) -> Result<(sec::PSECURITY_DESCRIPTOR, sec::PSID)> {
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Storage::FileSystem as fs;
    const READ_CONTROL: u32 = 0x2_0000;
    let w = wide_path(path);
    let share = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE;
    let flags = fs::FILE_FLAG_OPEN_REPARSE_POINT | fs::FILE_FLAG_BACKUP_SEMANTICS;
    let h = unsafe { fs::CreateFileW(w.as_ptr(), READ_CONTROL, share, null(), fs::OPEN_EXISTING, flags, null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        bail!("opening {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    let h = OwnedHandle(h);
    let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
    let mut owner: sec::PSID = null_mut();
    let rc = unsafe {
        GetSecurityInfo(h.0, SE_FILE_OBJECT, what, &mut owner, null_mut(), null_mut(), null_mut(), &mut sd)
    };
    if rc != 0 {
        bail!("reading the permissions of {}: {}", path.display(), error_text(rc));
    }
    Ok((sd, owner))
}

pub fn dacl_sddl(path: &Path) -> Result<String> {
    let (sd, _) = read_security(path, sec::DACL_SECURITY_INFORMATION)?;
    let text = sd_to_sddl(sd);
    unsafe { LocalFree(sd) };
    text
}

fn sd_to_sddl(sd: sec::PSECURITY_DESCRIPTOR) -> Result<String> {
    use windows_sys::Win32::Security::Authorization as az;
    let mut text: *mut u16 = null_mut();
    let ok = unsafe {
        az::ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, az::SDDL_REVISION_1, sec::DACL_SECURITY_INFORMATION, &mut text, null_mut())
    };
    if ok == 0 {
        bail!("reading a permission list: {}", error_text(unsafe { GetLastError() }));
    }
    let s = unsafe { from_pwstr(text) };
    unsafe { LocalFree(text as *mut c_void) };
    Ok(s)
}

/// A security descriptor made from its text form; freed on drop.
struct OwnedSd(sec::PSECURITY_DESCRIPTOR);

impl OwnedSd {
    fn parse(sddl: &str) -> Result<Self> {
        use windows_sys::Win32::Security::Authorization as az;
        let w = wide(sddl);
        let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
        if unsafe { az::ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), az::SDDL_REVISION_1, &mut sd, null_mut()) } == 0 {
            bail!("bad permission list {sddl}: {}", error_text(unsafe { GetLastError() }));
        }
        Ok(Self(sd))
    }
}

impl Drop for OwnedSd {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

/// The entries of a permission list as Windows itself writes them, so two can
/// be compared however they were put (without the flags before the entries).
pub fn sddl_aces(sddl: &str) -> Result<String> {
    let text = sd_to_sddl(OwnedSd::parse(sddl)?.0)?;
    let entries = &text[text.find('(').unwrap_or(text.len())..];
    Ok(format!("{}{entries}", if text.starts_with("D:P") { "P" } else { "" }))
}

/// Set a folder's permission list from its text form, passing it on to what is
/// inside. `protected` stops it taking entries from its parent; else the
/// parent's are added again.
pub fn set_dacl(path: &Path, sddl: &str, protected: bool) -> Result<()> {
    use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    let (_sd, dacl, inheritance) = dacl_to_set(sddl, protected)?;
    let w = wide_path(path);
    let rc = unsafe {
        SetNamedSecurityInfoW(w.as_ptr().cast_mut(), SE_FILE_OBJECT, sec::DACL_SECURITY_INFORMATION | inheritance, null_mut(), null_mut(), dacl, null())
    };
    if rc != 0 {
        bail!("Could not set the permissions of {}: {}", path.display(), error_text(rc));
    }
    Ok(())
}

/// The full "S-1-..." form of a SID given in any form, SDDL short names included.
pub fn full_sid(text: &str) -> Result<String> {
    let sid = OwnedSid::parse(text)?;
    unsafe { sid_to_string(sid.0) }.context("reading a SID")
}

fn open_for_query(path: &Path, flags: u32, share_delete: bool) -> Result<OwnedHandle> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let w = wide_path(path);
    let share = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | if share_delete { fs::FILE_SHARE_DELETE } else { 0 };
    let h = unsafe { fs::CreateFileW(w.as_ptr(), fs::FILE_READ_ATTRIBUTES, share, null(), fs::OPEN_EXISTING, flags, null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        bail!("opening {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    Ok(OwnedHandle(h))
}

fn handle_info(h: &OwnedHandle, path: &Path) -> Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let mut info: fs::BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { fs::GetFileInformationByHandle(h.0, &mut info) } == 0 {
        bail!("reading {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    Ok(info)
}

/// Where a path really is: links followed, short (8.3) names spelled out,
/// drive letters made with SUBST resolved. It must exist.
pub fn final_path(path: &Path) -> Result<String> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let h = open_for_query(path, fs::FILE_FLAG_BACKUP_SEMANTICS, true)?;
    let mut buf = vec![0u16; 32_768];
    let len = unsafe { fs::GetFinalPathNameByHandleW(h.0, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
    if len == 0 || len >= buf.len() {
        bail!("finding where {} is: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    let real = String::from_utf16_lossy(&buf[..len]);
    match real.strip_prefix(r"\\?\") {
        Some(local) if !local.starts_with(r"UNC\") => Ok(local.to_string()),
        _ => bail!("{} is not on this computer.", path.display()),
    }
}

/// Fail unless `path` is on a disk of this computer that keeps permissions.
pub fn needs_permission_disk(path: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let w = wide_path(path);
    let mut root = [0u16; 1024];
    if unsafe { fs::GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        bail!("finding the drive of {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    const DRIVE_FIXED: u32 = 3;
    const FILE_PERSISTENT_ACLS: u32 = 0x8;
    let mut flags = 0u32;
    let fixed = unsafe { fs::GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED;
    let known = unsafe {
        fs::GetVolumeInformationW(root.as_ptr(), null_mut(), 0, null_mut(), null_mut(), &mut flags, null_mut(), 0)
    } != 0;
    if !fixed || !known || flags & FILE_PERSISTENT_ACLS == 0 {
        bail!("The drive of {} can't keep permissions. Choose a folder on this computer's own disk.", path.display());
    }
    Ok(())
}

/// A folder held open, so that nobody can rename, delete or replace it while
/// its permissions are changed.
pub struct PinnedFolder(#[allow(dead_code)] OwnedHandle);
// A file handle belongs to the process, so any thread may hold and close it.
unsafe impl Send for PinnedFolder {}

/// Hold `path` open; refused when it is a link to another folder.
pub fn pin_folder(path: &Path) -> Result<PinnedFolder> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let h = open_for_query(path, fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT, false)?;
    let attributes = handle_info(&h, path)?.dwFileAttributes;
    if attributes & fs::FILE_ATTRIBUTE_REPARSE_POINT != 0 || attributes & fs::FILE_ATTRIBUTE_DIRECTORY == 0 {
        bail!("{} is a link to another folder, so its permissions were left alone.", path.display());
    }
    Ok(PinnedFolder(h))
}

fn id_of(info: &windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION) -> (u32, u64) {
    (info.dwVolumeSerialNumber, u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow))
}

/// Every name (hard link) of a file, each as a full path.
pub fn file_names(path: &Path) -> Result<Vec<String>> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let w = wide_path(path);
    let mut root = [0u16; 1024];
    if unsafe { fs::GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        bail!("finding the drive of {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    let root = from_wide_buf(&root);
    let root = root.trim_end_matches('\\');
    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    let find = unsafe { fs::FindFirstFileNameW(w.as_ptr(), 0, &mut len, buf.as_mut_ptr()) };
    if find == INVALID_HANDLE_VALUE {
        bail!("listing the names of {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    let mut names = Vec::new();
    let end = loop {
        names.push(format!("{root}{}", from_wide_buf(&buf)));
        len = buf.len() as u32;
        if unsafe { fs::FindNextFileNameW(find, &mut len, buf.as_mut_ptr()) } == 0 {
            break unsafe { GetLastError() };
        }
    };
    unsafe { fs::FindClose(find) };
    if end != ERROR_HANDLE_EOF {
        bail!("listing the names of {}: {}", path.display(), error_text(end));
    }
    Ok(names)
}

/// Which file a path leads to, as (disk, number on that disk), and how many
/// names it has.
pub fn file_info(path: &Path) -> Result<((u32, u64), u32)> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let h = open_for_query(path, fs::FILE_FLAG_OPEN_REPARSE_POINT | fs::FILE_FLAG_BACKUP_SEMANTICS, true)?;
    let info = handle_info(&h, path)?;
    Ok((id_of(&info), info.nNumberOfLinks))
}

/// A file or folder held open to change its permissions: whatever happens to
/// its name meanwhile, the change reaches this one and nothing else.
pub struct Held(OwnedHandle);

/// Hold `path` itself open (a link is not followed). `None` when it is a link
/// or not the file `id` names.
pub fn hold(path: &Path, id: (u32, u64)) -> Result<Option<Held>> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    const READ_CONTROL: u32 = 0x2_0000;
    const WRITE_DAC: u32 = 0x4_0000;
    let w = wide_path(path);
    let share = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE;
    let flags = fs::FILE_FLAG_OPEN_REPARSE_POINT | fs::FILE_FLAG_BACKUP_SEMANTICS;
    let h = unsafe {
        fs::CreateFileW(w.as_ptr(), READ_CONTROL | WRITE_DAC | fs::FILE_READ_ATTRIBUTES, share, null(), fs::OPEN_EXISTING, flags, null_mut())
    };
    if h == INVALID_HANDLE_VALUE {
        bail!("opening {}: {}", path.display(), error_text(unsafe { GetLastError() }));
    }
    let h = OwnedHandle(h);
    let info = handle_info(&h, path)?;
    let link = info.dwFileAttributes & fs::FILE_ATTRIBUTE_REPARSE_POINT != 0;
    Ok((!link && id_of(&info) == id).then_some(Held(h)))
}

/// Hold the file `id` open wherever its names are now; `None` when it no longer
/// exists. `volume` is any folder on its disk.
pub fn hold_id(volume: &Path, id: (u32, u64)) -> Result<Option<Held>> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    const READ_CONTROL: u32 = 0x2_0000;
    const WRITE_DAC: u32 = 0x4_0000;
    const INVALID_PARAMETER: u32 = 87;
    let hint = open_for_query(volume, fs::FILE_FLAG_BACKUP_SEMANTICS, true)?;
    let mut which: fs::FILE_ID_DESCRIPTOR = unsafe { std::mem::zeroed() };
    which.dwSize = std::mem::size_of::<fs::FILE_ID_DESCRIPTOR>() as u32;
    which.Type = fs::FileIdType;
    which.Anonymous.FileId = id.1 as i64;
    let share = fs::FILE_SHARE_READ | fs::FILE_SHARE_WRITE | fs::FILE_SHARE_DELETE;
    let flags = fs::FILE_FLAG_OPEN_REPARSE_POINT | fs::FILE_FLAG_BACKUP_SEMANTICS;
    let h = unsafe { fs::OpenFileById(hint.0, &which, READ_CONTROL | WRITE_DAC | fs::FILE_READ_ATTRIBUTES, share, null(), flags) };
    if h == INVALID_HANDLE_VALUE {
        let error = unsafe { GetLastError() };
        if error == INVALID_PARAMETER {
            return Ok(None);
        }
        bail!("opening a file by its number: {}", error_text(error));
    }
    let h = OwnedHandle(h);
    let info = handle_info(&h, volume)?;
    Ok((id_of(&info) == id).then_some(Held(h)))
}

impl Held {
    /// Which file this is and how many names it has.
    pub fn info(&self) -> Result<((u32, u64), u32)> {
        let info = handle_info(&self.0, Path::new("a held file"))?;
        Ok((id_of(&info), info.nNumberOfLinks))
    }

    /// One of the file's names, as a full path.
    pub fn path(&self) -> Result<String> {
        use windows_sys::Win32::Storage::FileSystem as fs;
        let mut buf = vec![0u16; 32_768];
        let len = unsafe { fs::GetFinalPathNameByHandleW(self.0 .0, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        if len == 0 || len >= buf.len() {
            bail!("finding a held file: {}", error_text(unsafe { GetLastError() }));
        }
        let path = String::from_utf16_lossy(&buf[..len]);
        Ok(path.strip_prefix(r"\\?\").unwrap_or(&path).to_string())
    }

    /// The held file's permission list, as [`dacl_sddl`] gives it.
    pub fn dacl_sddl(&self) -> Result<String> {
        use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
        let mut sd: sec::PSECURITY_DESCRIPTOR = null_mut();
        let rc = unsafe {
            GetSecurityInfo(self.0 .0, SE_FILE_OBJECT, sec::DACL_SECURITY_INFORMATION, null_mut(), null_mut(), null_mut(), null_mut(), &mut sd)
        };
        if rc != 0 {
            bail!("reading permissions: {}", error_text(rc));
        }
        let text = sd_to_sddl(sd);
        unsafe { LocalFree(sd) };
        text
    }

    /// Store this list on the held file exactly as written: nothing is taken
    /// from a parent folder, and nothing is passed to any other file.
    pub fn store_dacl(&self, sddl: &str) -> Result<()> {
        let sd = OwnedSd::parse(sddl)?;
        // Keeps the note that the list was worked out from a parent.
        let head = &sddl[..sddl.find('(').unwrap_or(sddl.len())];
        if head.contains("AI") {
            let bit = sec::SE_DACL_AUTO_INHERIT_REQ | sec::SE_DACL_AUTO_INHERITED;
            if unsafe { sec::SetSecurityDescriptorControl(sd.0, bit, bit) } == 0 {
                bail!("preparing permissions: {}", error_text(unsafe { GetLastError() }));
            }
        }
        if unsafe { sec::SetKernelObjectSecurity(self.0 .0, sec::DACL_SECURITY_INFORMATION, sd.0) } == 0 {
            bail!("Could not set permissions: {}", error_text(unsafe { GetLastError() }));
        }
        Ok(())
    }

    /// Like [`set_dacl`], on the held file.
    pub fn set_dacl(&self, sddl: &str, protected: bool) -> Result<()> {
        use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SE_FILE_OBJECT};
        let (_sd, dacl, inheritance) = dacl_to_set(sddl, protected)?;
        let rc = unsafe {
            SetSecurityInfo(self.0 .0, SE_FILE_OBJECT, sec::DACL_SECURITY_INFORMATION | inheritance, null_mut(), null_mut(), dacl, null())
        };
        if rc != 0 {
            bail!("Could not set permissions: {}", error_text(rc));
        }
        Ok(())
    }
}

/// The SID of a file or folder's owner.
pub fn owner_sid(path: &Path) -> Result<String> {
    let (sd, owner) = read_security(path, sec::OWNER_SECURITY_INFORMATION)?;
    let text = unsafe { sid_to_string(owner) };
    unsafe { LocalFree(sd) };
    text.context("reading an owner's SID")
}

/// What Windows itself would let the account `sid` do to a file or folder with
/// this owner and permission list (`D:...`), its groups included.
pub fn effective_rights(sid: &str, owner: &str, dacl: &str) -> Result<u32> {
    use windows_sys::Win32::Security::Authorization as az;
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    let sd = OwnedSd::parse(&format!("O:{owner}G:{owner}{dacl}"))?;
    // Entries written as "generic read" and so on mean the file rights here.
    let mapping = sec::GENERIC_MAPPING {
        GenericRead: 0x12_0089,
        GenericWrite: 0x12_0116,
        GenericExecute: 0x12_00A0,
        GenericAll: 0x1F_01FF,
    };
    let (mut present, mut defaulted) = (0, 0);
    let mut acl: *mut sec::ACL = null_mut();
    if unsafe { sec::GetSecurityDescriptorDacl(sd.0, &mut present, &mut acl, &mut defaulted) } != 0 && !acl.is_null() {
        for i in 0..u32::from(unsafe { (*acl).AceCount }) {
            let mut ace: *mut c_void = null_mut();
            if unsafe { sec::GetAce(acl, i, &mut ace) } != 0 && !ace.is_null() {
                // Allow and deny entries both hold their rights right after the header.
                let mask = unsafe { &mut (*(ace as *mut sec::ACCESS_ALLOWED_ACE)).Mask };
                unsafe { sec::MapGenericMask(mask, &mapping) };
            }
        }
    }
    let account = OwnedSid::parse(sid)?;
    let mut manager: az::AUTHZ_RESOURCE_MANAGER_HANDLE = null_mut();
    let ok = unsafe {
        az::AuthzInitializeResourceManager(az::AUTHZ_RM_FLAG_NO_AUDIT, None, None, None, null(), &mut manager)
    };
    if ok == 0 {
        bail!("checking permissions: {}", error_text(unsafe { GetLastError() }));
    }
    let mut context: az::AUTHZ_CLIENT_CONTEXT_HANDLE = null_mut();
    let luid = LUID { LowPart: 0, HighPart: 0 };
    let ok = unsafe { az::AuthzInitializeContextFromSid(0, account.0, manager, null(), luid, null(), &mut context) };
    let mut result = Err(anyhow::anyhow!("checking what {sid} may do: {}", error_text(unsafe { GetLastError() })));
    if ok != 0 {
        let request = az::AUTHZ_ACCESS_REQUEST {
            DesiredAccess: MAXIMUM_ALLOWED,
            PrincipalSelfSid: null_mut(),
            ObjectTypeList: null_mut(),
            ObjectTypeListLength: 0,
            OptionalArguments: null_mut(),
        };
        let (mut granted, mut audit, mut error) = (0u32, 0u32, 0u32);
        let mut reply = az::AUTHZ_ACCESS_REPLY {
            ResultListLength: 1,
            GrantedAccessMask: &mut granted,
            SaclEvaluationResults: &mut audit,
            Error: &mut error,
        };
        let ok = unsafe { az::AuthzAccessCheck(0, context, &request, null_mut(), sd.0, null(), 0, &mut reply, null_mut()) };
        result = if ok != 0 {
            // "Access denied" here only means nothing at all is allowed.
            Ok(if error == 0 { granted } else { 0 })
        } else {
            Err(anyhow::anyhow!("checking what {sid} may do: {}", error_text(unsafe { GetLastError() })))
        };
        unsafe { az::AuthzFreeContext(context) };
    }
    unsafe { az::AuthzFreeResourceManager(manager) };
    result
}

/// What the two ways of setting a list need; `dacl` lives as long as the first.
fn dacl_to_set(sddl: &str, protected: bool) -> Result<(OwnedSd, *mut sec::ACL, u32)> {
    let sd = OwnedSd::parse(sddl)?;
    let (mut present, mut defaulted) = (0, 0);
    let mut dacl: *mut sec::ACL = null_mut();
    if unsafe { sec::GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) } == 0 || present == 0 || dacl.is_null() {
        bail!("bad permission list {sddl}");
    }
    let inheritance = if protected { sec::PROTECTED_DACL_SECURITY_INFORMATION } else { sec::UNPROTECTED_DACL_SECURITY_INFORMATION };
    Ok((sd, dacl, inheritance))
}

/// The major version a program file says it is (9 for Miracle 9.x).
pub fn file_major_version(path: &Path) -> Option<u32> {
    use windows_sys::Win32::Storage::FileSystem as fs;
    let w = wide_path(path);
    let size = unsafe { fs::GetFileVersionInfoSizeW(w.as_ptr(), null_mut()) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    if unsafe { fs::GetFileVersionInfoW(w.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    let root = wide("\\");
    let mut info: *mut c_void = null_mut();
    let mut len = 0u32;
    if unsafe { fs::VerQueryValueW(data.as_ptr().cast(), root.as_ptr(), &mut info, &mut len) } == 0
        || info.is_null()
        || (len as usize) < std::mem::size_of::<fs::VS_FIXEDFILEINFO>()
    {
        return None;
    }
    let info = unsafe { &*(info as *const fs::VS_FIXEDFILEINFO) };
    Some(info.dwFileVersionMS >> 16).filter(|major| *major > 0)
}

/// What a shortcut (.lnk) opens: (program, arguments, working folder). Read
/// with the Windows shell, on a thread of its own (COM needs one set up for it).
pub fn resolve_shortcut(path: &Path) -> Result<(String, String, String)> {
    let path = path.to_path_buf();
    std::thread::spawn(move || -> Result<(String, String, String)> {
        use windows::core::{Interface, PCWSTR};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ,
        };
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let result = (|| -> windows::core::Result<(String, String, String)> {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let file: IPersistFile = link.cast()?;
                let w = wide_path(&path);
                file.Load(PCWSTR(w.as_ptr()), STGM_READ)?;
                let mut target = vec![0u16; 1024];
                link.GetPath(&mut target, null_mut(), 0)?;
                let mut args = vec![0u16; 4096];
                link.GetArguments(&mut args)?;
                let mut dir = vec![0u16; 1024];
                link.GetWorkingDirectory(&mut dir)?;
                Ok((from_wide_buf(&target), from_wide_buf(&args), from_wide_buf(&dir)))
            })();
            if init.is_ok() {
                CoUninitialize();
            }
            result.map_err(|e| anyhow::anyhow!("Could not read the shortcut '{}': {}", path.display(), e.message()))
        }
    })
    .join()
    .map_err(|_| anyhow::anyhow!("reading the shortcut failed"))?
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

/// The IPv4 addresses of network adapters that are up, skipping adapters
/// whose name starts with one of `skip` (case does not matter).
pub fn ipv4_addresses(skip: &[&str]) -> Vec<std::net::Ipv4Addr> {
    use windows_sys::Win32::NetworkManagement::IpHelper as ip;
    use windows_sys::Win32::Networking::WinSock::{IpDadStatePreferred, AF_INET, SOCKADDR_IN};
    let mut found = Vec::new();
    let flags = ip::GAA_FLAG_SKIP_ANYCAST | ip::GAA_FLAG_SKIP_MULTICAST | ip::GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buf: Vec<u64>;
    loop {
        buf = vec![0u64; (size as usize).div_ceil(8)];
        let rc = unsafe { ip::GetAdaptersAddresses(AF_INET as u32, flags, null(), buf.as_mut_ptr().cast(), &mut size) };
        match rc {
            0 => break,
            111 => continue, // ERROR_BUFFER_OVERFLOW: size now holds what is needed
            _ => return found,
        }
    }
    unsafe {
        let mut adapter = buf.as_ptr() as *const ip::IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = &*adapter;
            adapter = a.Next;
            if a.OperStatus != windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp {
                continue;
            }
            let name = from_pwstr(a.FriendlyName).to_lowercase();
            if skip.iter().any(|s| name.starts_with(&s.to_lowercase())) {
                continue;
            }
            let mut unicast = a.FirstUnicastAddress;
            while !unicast.is_null() {
                let u = &*unicast;
                unicast = u.Next;
                if u.DadState != IpDadStatePreferred || u.Address.lpSockaddr.is_null() {
                    continue;
                }
                if (*u.Address.lpSockaddr).sa_family != AF_INET {
                    continue;
                }
                let sin = &*(u.Address.lpSockaddr as *const SOCKADDR_IN);
                found.push(std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr)));
            }
        }
    }
    found
}
