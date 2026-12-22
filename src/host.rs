//! Changes to Windows accounts on the machine the portal runs on.
//!
//! A portal user's sessions run as a local Windows account. That account is in
//! one of two modes:
//!
//! - **app** (restricted): Run, the command prompt, PowerShell, Task Manager,
//!   the registry editor, Control Panel and drive C: are blocked by
//!   per-account policies, and the portal offers the user only the apps
//!   assigned to them, never a desktop;
//! - **full**: a normal Windows desktop, which the portal offers the user as
//!   "Desktop" next to their apps.
//!
//! The mode lives in the account's own registry hive (HKCU of that account), so
//! it is read and changed there; the portal only keeps a short-lived copy (see
//! [`desktop_mode_cached`]). A change applies the next time a session starts; a
//! session already open keeps its mode.
//!
//! Changing another account's hive needs administrator rights, so the portal
//! must run as an administrator for this to work.
//!
//! Everything here calls Windows directly (see `win.rs`); only "Fix everything"
//! (`host_setup.ps1`) and the launcher's closer still use PowerShell. The
//! launcher itself is a small program of its own (`launcher/main.rs`).

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// One change at a time per Windows account (two at once could load the same
/// hive twice). Different accounts don't wait for each other.
#[cfg_attr(not(windows), allow(dead_code))]
async fn lock_account(name: &str) -> tokio::sync::OwnedMutexGuard<()> {
    static LOCKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::LazyLock::new(Default::default);
    let lock = LOCKS.lock().unwrap().entry(name.to_lowercase()).or_default().clone();
    lock.lock_owned().await
}

/// Run blocking Windows calls off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.context("a Windows step stopped unexpectedly")
}

/// The account's mode: `"app"`, `"full"`, or `"missing"` when no local Windows
/// account has that name.
pub async fn desktop_mode(win_username: &str) -> Result<String> {
    remember(win_username, run("read", win_username, None, None).await)
}

/// [`desktop_mode`], answered from memory when it was read in the last
/// [`MODE_TTL`]. Changes made through the portal update the copy at once.
pub async fn desktop_mode_cached(win_username: &str) -> Result<String> {
    let key = win_username.to_lowercase();
    if let Some((mode, at)) = MODES.lock().unwrap().get(&key) {
        if at.elapsed() < MODE_TTL {
            return Ok(mode.clone());
        }
    }
    desktop_mode(win_username).await
}

/// How long a desktop mode read from Windows is trusted.
const MODE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

static MODES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>> =
    std::sync::LazyLock::new(Default::default);

fn remember(win_username: &str, mode: Result<String>) -> Result<String> {
    let key = win_username.to_lowercase();
    let mut modes = MODES.lock().unwrap();
    match &mode {
        Ok(m) => {
            modes.insert(key, (m.clone(), std::time::Instant::now()));
        }
        Err(_) => {
            modes.remove(&key);
        }
    }
    mode
}

/// Switch the account to a full desktop (`true`) or restrict it (`false`).
/// Returns the mode now in effect.
pub async fn set_desktop_mode(win_username: &str, full: bool, launch: Option<&Launch>) -> Result<String> {
    let launch = if full { None } else { launch };
    #[cfg(windows)]
    if !full {
        // Once per run is enough (it also sets the folder's permissions).
        static INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let present = shell_dir().join(LAUNCHER_EXE).exists() && shell_dir().join("app-close.ps1").exists();
        if !(present && INSTALLED.load(std::sync::atomic::Ordering::Relaxed)) {
            blocking(install_launcher_files).await??;
            INSTALLED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    remember(win_username, run(if full { "full" } else { "app" }, win_username, None, launch).await)
}

/// Before the portal signs a restricted account in: put back the rights Windows
/// needs to load its profile, move an NTUSER.MAN aside, remove its sign-in
/// script and turn its scheduled tasks off. Returns what was done, for
/// Activity; an error when the account must not be signed in.
pub async fn prepare_sign_in(win_username: &str) -> Result<Vec<String>> {
    #[cfg(windows)]
    {
        let _one_at_a_time = lock_account(win_username).await;
        let name = win_username.to_string();
        blocking(move || imp::prepare_sign_in(&name)).await?
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        Ok(Vec::new())
    }
}

/// After the sign-in: whether Windows made a restricted session (`None`: not
/// signed in yet, or an account that need not be restricted), and what was
/// done about it, for Activity.
pub async fn signed_in_restricted(win_username: &str) -> (Option<bool>, Option<String>) {
    #[cfg(windows)]
    {
        let name = win_username.to_string();
        match blocking(move || imp::signed_in_restricted(&name)).await.and_then(|r| r) {
            Ok(answer) => answer,
            Err(e) => {
                tracing::warn!("checking the session of {win_username}: {e:#}");
                (None, None)
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        (None, None)
    }
}

/// A permission list (SDDL) with what Windows needs to load a profile: nothing
/// denied, and SYSTEM, administrators and the account itself with everything
/// (`full`: "FA" for files, "KA" for registry keys). `None` when it has that.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn repaired_rights(sddl: &str, sid: &str, full: &str, container: bool) -> Option<String> {
    let start = sddl.find('(').unwrap_or(sddl.len());
    let (head, list) = sddl.split_at(start);
    let aces: Vec<&str> = list.split_inclusive(')').collect();
    let fields = |ace: &str| ace.trim_matches(['(', ')']).split(';').map(str::to_string).collect::<Vec<_>>();
    let kept: Vec<&str> = aces.iter().copied().filter(|a| !fields(a)[0].starts_with(['D', 'X']) || fields(a)[0] == "XA").collect();
    let has = |who: &str| {
        kept.iter().any(|ace| {
            let f = fields(ace);
            f.len() > 5 && f[0] == "A" && !f[1].contains("IO") && (f[2] == full || f[2] == "GA") && f[5] == who
        })
    };
    let missing: Vec<&str> = ["SY", "BA", sid].into_iter().filter(|who| !has(who)).collect();
    if kept.len() == aces.len() && missing.iter().all(|who| *who == "BA") {
        return None;
    }
    let flags = if container { "OICI" } else { "" };
    let added: String = missing.iter().map(|who| format!("(A;{flags};{full};;;{who})")).collect();
    Some(format!("{head}{added}{}", kept.concat()))
}

/// A file Windows wrote, as text: scheduled tasks are UTF-16 with a mark.
#[cfg_attr(not(windows), allow(dead_code))]
fn utf16_text(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => String::from_utf16_lossy(&rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Whether a scheduled task's file is one that is on, runs as one of `names`
/// while that account is signed in, and runs something the account could have
/// chosen. Windows makes tasks for each account too, which start a component of
/// the whole computer (`machine` knows those) and cannot be turned off.
#[cfg_attr(not(windows), allow(dead_code))]
fn sign_in_task(xml: &str, names: &[String], machine: impl Fn(&str) -> bool) -> bool {
    let part = |tag: &str| {
        let from = xml.find(&format!("<{tag}"))?;
        let to = xml[from..].find(&format!("</{tag}>"))?;
        Some(&xml[from..from + to])
    };
    let value = |block: &str, tag: &str| {
        let from = block.find(&format!("<{tag}>"))? + tag.len() + 2;
        Some(block[from..from + block[from..].find('<')?].trim().to_string())
    };
    let Some(principals) = part("Principals") else { return false };
    let as_them = value(principals, "UserId").is_some_and(|id| names.iter().any(|n| n.eq_ignore_ascii_case(&id)));
    let stored_password = value(principals, "LogonType").is_some_and(|t| t != "InteractiveToken");
    let off = part("Settings").and_then(|s| value(s, "Enabled")).is_some_and(|on| on == "false");
    let Some(actions) = part("Actions") else { return false };
    let windows_own = !actions.contains("<Exec>") && value(actions, "ClassId").is_some_and(|class| machine(&class));
    as_them && !stored_password && !off && !windows_own
}

/// The program a restricted (black-screen) account opens.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    /// A program or a shortcut to one.
    pub program: String,
    /// The app's data folder (for Miracle, the company folder it opens).
    pub work_dir: Option<String>,
    /// "miracle", or None for any other program (see [`PROFILE_MIRACLE`]).
    pub profile: Option<String>,
}

/// The Miracle accounting program: opened on the app's company folder and
/// closed the way Miracle needs (see CLOSER_PS1).
pub const PROFILE_MIRACLE: &str = "miracle";

/// Fail early, before an account is made for it, when a program can't be set
/// up: it isn't there, or the launcher can't be put in place.
pub async fn check_program(launch: Option<&Launch>) -> Result<()> {
    #[cfg(windows)]
    if let Some(launch) = launch.filter(|l| !l.program.is_empty()).cloned() {
        blocking(move || {
            install_launcher_files()?;
            imp::resolve_launch(&launch).map(|_| ())
        })
        .await??;
    }
    #[cfg(not(windows))]
    let _ = launch;
    Ok(())
}

/// Create a local Windows account for a portal user: a standard user in the
/// "Portal RDP Users" group, password never expires, restricted.
pub async fn create_account(win_username: &str, password: &str) -> Result<()> {
    check_account_name(win_username)?;
    remember(win_username, run("create", win_username, Some(password), None).await).map(|_| ())
}

/// Delete a Windows account the portal manages (a member of "Portal RDP Users",
/// never an administrator) and its profile folder. Sessions it still has are
/// signed out first. Returns the profile folder when Windows could not remove
/// it (it is left on disk).
pub async fn delete_account(win_username: &str) -> Result<Option<String>> {
    #[cfg(windows)]
    {
        let _one_at_a_time = lock_account(win_username).await;
        let name = win_username.to_string();
        let Some(user) = blocking(move || imp::managed_for_delete(&name)).await?? else {
            remember(win_username, Ok("missing".to_string()))?;
            return Ok(None);
        };
        let left = delete_signed_out(user, true).await?;
        remember(win_username, Ok("missing".to_string()))?;
        Ok(left)
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        bail!("Windows accounts can only be changed when the portal runs on Windows.")
    }
}

/// Sign the account out of Windows, then delete it (and, with `files`, its
/// profile folder, retried for up to 10 s while Windows lets go of it).
#[cfg(windows)]
async fn delete_signed_out(user: crate::win::UserInfo, files: bool) -> Result<Option<String>> {
    let name = user.name.clone();
    if blocking(move || sign_out_blocking(&name)).await? > 0 {
        crate::progress::step(format!("Signed {} out of Windows…", user.name));
    }
    crate::progress::step(format!("Deleting the Windows account {}…", user.name));
    let left = blocking(move || imp::delete_with_profile(&user, files)).await??;
    Ok(left)
}

/// Windows' rules for local account names.
pub fn check_account_name(name: &str) -> Result<()> {
    let bad = |c: char| c.is_control() || "\"/\\[]:;|=,+*?<>@".contains(c);
    if name.is_empty() || name.chars().count() > 20 || name.ends_with('.') || name.trim() != name || name.chars().any(bad) {
        bail!("A Windows account name has 1–20 characters, no spaces at the ends, and none of \" / \\ [ ] : ; | = , + * ? < > @");
    }
    Ok(())
}

#[cfg(windows)]
async fn run(action: &str, win_username: &str, password: Option<&str>, launch: Option<&Launch>) -> Result<String> {
    let _one_at_a_time = lock_account(win_username).await;
    let (action, name) = (action.to_string(), win_username.to_string());
    let password = password.map(str::to_string);
    let launch = launch.cloned();
    blocking(move || imp::mode(&action, &name, password.as_deref(), launch.as_ref())).await?
}

#[cfg(not(windows))]
async fn run(_action: &str, _win_username: &str, _password: Option<&str>, _launch: Option<&Launch>) -> Result<String> {
    bail!("Windows accounts can only be changed when the portal runs on Windows.")
}

// ---------------------------------------------------------------------------
// Every local Windows account, not only the portal's
// ---------------------------------------------------------------------------

/// The local Windows accounts on this computer, except Windows' built-in ones
/// (Administrator, Guest, DefaultAccount, WDAGUtilityAccount). Each is
/// `{name, full_name, description, enabled, is_admin, portal, me, microsoft,
/// last_logon}`; `me` is the account the portal runs as (the computer's owner).
pub async fn list_accounts() -> Result<Vec<serde_json::Value>> {
    #[cfg(windows)]
    return blocking(imp::list).await?;
    #[cfg(not(windows))]
    bail!("Windows accounts can only be changed when the portal runs on Windows.")
}

/// Changes to one account; `None` leaves that detail as it is.
#[derive(Default, Clone)]
pub struct AccountChanges {
    pub full_name: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub password: Option<String>,
}

/// Change an account's details. Built-in accounts are refused, and so is
/// turning off the account the portal runs as.
pub async fn update_account(name: &str, changes: &AccountChanges) -> Result<()> {
    #[cfg(windows)]
    {
        let _one_at_a_time = lock_account(name).await;
        let (name, changes) = (name.to_string(), changes.clone());
        blocking(move || imp::update(&name, &changes)).await?
    }
    #[cfg(not(windows))]
    {
        let _ = (name, changes);
        bail!("Windows accounts can only be changed when the portal runs on Windows.")
    }
}

/// Delete any local account except Windows administrators, built-in accounts
/// and the account the portal runs as; with `files`, its profile folder too.
/// Sessions it has open are signed out first (their unsaved work is lost).
/// Returns the profile folder when it had to be left on disk.
pub async fn delete_any_account(name: &str, files: bool) -> Result<Option<String>> {
    #[cfg(windows)]
    {
        let _one_at_a_time = lock_account(name).await;
        let who = name.to_string();
        // The protected accounts are refused before anything is touched.
        let user = blocking(move || imp::can_delete(&who)).await??;
        let left = delete_signed_out(user, files).await?;
        remember(name, Ok("missing".to_string()))?;
        Ok(left)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, files);
        bail!("Windows accounts can only be changed when the portal runs on Windows.")
    }
}

/// Whether `password` is the account's Windows password. Only for local
/// accounts; a Microsoft account's password can't be checked here.
pub async fn check_password(name: &str, password: &str) -> Result<bool> {
    #[cfg(windows)]
    {
        let (name, password) = (name.to_string(), password.to_string());
        blocking(move || imp::check(&name, &password)).await?
    }
    #[cfg(not(windows))]
    {
        let _ = (name, password);
        bail!("Windows accounts can only be changed when the portal runs on Windows.")
    }
}

/// The Windows side of the account functions above. Every rule and message is
/// the one the PowerShell scripts had before.
#[cfg(windows)]
mod imp {
    use super::{old_shell_dir, shell_dir, AccountChanges, Launch, LAUNCHER_EXE, SCRIPT_LAUNCHER, SEAL};
    use crate::win::{self, Hive, Key, UserInfo};
    use anyhow::Context;
    use anyhow::{anyhow, bail, Result};
    use serde_json::{json, Value};

    pub const PORTAL_GROUP: &str = "Portal RDP Users";
    const NOT_ADMIN: &str = "The portal is not running as an administrator, so it cannot read or change Windows accounts.";

    /// Administrator, Guest, DefaultAccount, WDAGUtilityAccount.
    fn builtin(sid: &str) -> bool {
        ["-500", "-501", "-503", "-504"].iter().any(|rid| sid.ends_with(rid))
    }

    fn admin_sids() -> Result<Vec<String>> {
        Ok(win::administrators()?.into_iter().map(|(sid, _)| sid).collect())
    }

    fn portal_sids() -> Result<Option<Vec<String>>> {
        Ok(win::group_members(PORTAL_GROUP)?.map(|m| m.into_iter().map(|(sid, _)| sid).collect()))
    }

    /// The account, refusing missing and built-in ones (the accounts script's rules).
    fn existing(name: &str) -> Result<UserInfo> {
        let Some(user) = win::user_info(name)? else {
            bail!("There is no Windows account named {name} on this computer.");
        };
        if builtin(&user.sid) {
            bail!("{} is one of Windows' built-in accounts; the portal leaves those alone.", user.name);
        }
        Ok(user)
    }

    fn require_admin() -> Result<()> {
        if !win::is_elevated() {
            bail!(NOT_ADMIN);
        }
        Ok(())
    }

    pub fn list() -> Result<Vec<Value>> {
        require_admin()?;
        let me = win::my_sid()?;
        let admins = admin_sids()?;
        let portal = portal_sids()?.unwrap_or_default();
        let mut list = Vec::new();
        for name in win::user_names()? {
            let Some(u) = win::user_info(&name)? else { continue };
            if builtin(&u.sid) {
                continue;
            }
            list.push(json!({
                "name": u.name,
                "full_name": u.full_name,
                "description": u.comment,
                "enabled": u.enabled(),
                "is_admin": admins.contains(&u.sid),
                "portal": portal.contains(&u.sid),
                "me": u.sid == me,
                "microsoft": win::is_microsoft(&u.name),
                "last_logon": if u.last_logon == 0 { Value::Null } else { json!(i64::from(u.last_logon)) },
            }));
        }
        Ok(list)
    }

    pub fn check(name: &str, password: &str) -> Result<bool> {
        require_admin()?;
        let user = existing(name)?;
        Ok(win::check_password(&user.name, password))
    }

    pub fn update(name: &str, changes: &AccountChanges) -> Result<()> {
        require_admin()?;
        let user = existing(name)?;
        let name = user.name.as_str();
        if changes.enabled == Some(false) && user.sid == win::my_sid()? {
            bail!("{name} is the account Access Portal runs as; it can't be turned off.");
        }
        if let Some(v) = &changes.full_name {
            win::set_full_name(name, v)?;
        }
        if let Some(v) = &changes.description {
            if v.encode_utf16().count() > 48 {
                bail!("Windows allows at most 48 characters in a description.");
            }
            win::set_comment(name, v)?;
        }
        if let Some(v) = &changes.password {
            if win::is_microsoft(name) {
                bail!("{name} signs in with a Microsoft account; change its password at account.microsoft.com.");
            }
            win::set_password(name, v)?;
        }
        if let Some(on) = changes.enabled {
            win::set_enabled(name, on)?;
        }
        Ok(())
    }

    /// The accounts script's delete rules: never the portal's own account,
    /// never an administrator.
    pub fn can_delete(name: &str) -> Result<UserInfo> {
        require_admin()?;
        let user = existing(name)?;
        if user.sid == win::my_sid()? {
            bail!("{} is the account Access Portal runs as; it can't be deleted.", user.name);
        }
        if admin_sids()?.contains(&user.sid) {
            bail!("{} is a Windows administrator account; the portal never deletes those.", user.name);
        }
        Ok(user)
    }

    /// The account script's delete rules for a portal user's own account: only
    /// members of "Portal RDP Users", never administrators. `None` when the
    /// account doesn't exist (nothing to delete).
    pub fn managed_for_delete(name: &str) -> Result<Option<UserInfo>> {
        let Some(user) = win::user_info(name)? else { return Ok(None) };
        require_admin()?;
        if admin_sids()?.contains(&user.sid) {
            bail!("{name} is a Windows administrator account; the portal never deletes those.");
        }
        if !portal_sids()?.unwrap_or_default().contains(&user.sid) {
            bail!("{name} isn't in the '{PORTAL_GROUP}' group, so the portal doesn't manage it and won't delete it.");
        }
        Ok(Some(user))
    }

    /// Delete the account, then (with `files`) its profile. Windows can take a
    /// few seconds to let go of a profile after its last sign-out, so the
    /// removal is retried for up to 10 s. Returns the folder if it is still
    /// there afterwards.
    pub fn delete_with_profile(user: &UserInfo, files: bool) -> Result<Option<String>> {
        let folder = win::profile_path(&user.sid);
        win::delete_user(&user.name)?;
        if !files {
            return Ok(None);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut last_error = 0;
        while win::has_profile(&user.sid) {
            match win::delete_profile(&user.sid) {
                Ok(()) => break,
                Err(code) => last_error = code,
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        match folder.filter(|f| f.exists()) {
            Some(f) => {
                let shown = f.display().to_string();
                tracing::warn!(
                    "deleted Windows account {} but its profile folder {shown} is still there ({})",
                    user.name,
                    if last_error == 0 { "no error from Windows".to_string() } else { win::error_text(last_error) }
                );
                Ok(Some(shown))
            }
            None => {
                tracing::info!("deleted Windows account {} and its profile", user.name);
                Ok(None)
            }
        }
    }

    // --- desktop mode ------------------------------------------------------

    // A restricted account can run one program on a black screen instead of the
    // desktop: its shell is a small launcher that starts the program the portal
    // chose for it and signs the session out when the program closes. Windows
    // Home delivers but refuses to launch an RDP "alternate shell", so the
    // launch is done through the account's own shell, which Home does run.
    const OLD_SHELL: &str = r"*\access-portal\*-shell.vbs*";
    /// The script this launcher replaced.
    const SCRIPT_SHELL: &str = r"*\app-shell.vbs*";

    /// Whether a Shell value is one of ours, of any version.
    fn our_shell(shell: &str) -> bool {
        like(shell, OLD_SHELL) || like(shell, SCRIPT_SHELL) || like(shell, &format!(r"*\{LAUNCHER_EXE}*"))
    }

    /// The Shell value that starts the launcher. Windows opens the desktop when
    /// it can't start the Shell program itself (a launcher removed or blocked
    /// by an antivirus), so the program named is one Windows always has, which
    /// then starts the launcher: without it the screen stays black. Windows
    /// also opens the desktop for a value longer than [`SHELL_LIMIT`].
    fn launcher_shell() -> String {
        let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        format!("{windows}\\System32\\conhost.exe --headless \"{}\"", shell_dir().join(LAUNCHER_EXE).display())
    }

    const SHELL_LIMIT: usize = 259;

    /// Point an account still set up with an earlier version's launcher (the
    /// script, or the program under ProgramData: exactly this portal's) at the
    /// launcher; its program settings stay. A session already open keeps the
    /// one it runs.
    /// An account restricted before the settings were protected gets them
    /// protected here too (see [`seal`]).
    pub fn move_to_launcher(name: &str, portal_user: bool) -> Result<bool> {
        let Some(user) = win::user_info(name)? else { return Ok(false) };
        // Other accounts' settings are never opened: loading them while their
        // owner signs in could give that sign-in a temporary profile.
        if !portal_user && !portal_sids()?.unwrap_or_default().contains(&user.sid) {
            return Ok(false);
        }
        if builtin(&user.sid) || !win::has_profile(&user.sid) {
            return Ok(false);
        }
        let dir = win::profile_path(&user.sid).ok_or_else(|| anyhow!("Could not open the settings of {name}."))?;
        let Some(hive) = Hive::open(&user.sid, &dir)? else {
            bail!("Could not open the settings of {name}.");
        };
        let moved = move_shell(hive.root())?;
        // Never an administrator, whatever its settings say.
        let sealed = !admin_sids()?.contains(&user.sid) && needs_seal(hive.root())?;
        if sealed {
            seal(hive.root())?;
        }
        if moved || sealed {
            record(&user.sid, "app")?;
        }
        Ok(moved)
    }

    fn move_shell(root: &Key) -> Result<bool> {
        let Some(k) = root.open_sub(WINLOGON, true)? else { return Ok(false) };
        let shell = k.get_string("Shell").unwrap_or_default().to_lowercase();
        let old = [SCRIPT_LAUNCHER, LAUNCHER_EXE]
            .iter()
            .any(|file| shell.contains(&old_shell_dir().join(file).display().to_string().to_lowercase()));
        if !old {
            return Ok(false);
        }
        // Without the mark the launcher would take the account for one that was
        // given a full desktop again.
        root.create_sub(MARKER)?.set_dword("Restricted", 1)?;
        k.set_string("Shell", &launcher_shell())?;
        Ok(true)
    }

    fn seal_of(root: &Key) -> Result<Option<u32>> {
        Ok(root.open_sub(SYSTEM, false)?.and_then(|k| k.get_dword(SEAL_VALUE)))
    }

    fn marked(root: &Key) -> Result<bool> {
        Ok(root
            .open_sub(MARKER, false)?
            .is_some_and(|k| k.get_dword("Restricted") == Some(1) || k.get_string("Restricted").as_deref() == Some("1")))
    }

    fn shell_of(root: &Key) -> Result<String> {
        Ok(root.open_sub(WINLOGON, false)?.and_then(|k| k.get_string("Shell")).unwrap_or_default())
    }

    /// The program an account is set up with: the protected copy, else the one
    /// an earlier version left.
    fn program_of(root: &Key) -> Result<String> {
        for key in [PROTECTED, MARKER] {
            if let Some(program) = root.open_sub(key, false)?.and_then(|k| k.get_string("Program")) {
                return Ok(program);
            }
        }
        Ok(String::new())
    }

    /// Restricted by a version that left the settings where the account could
    /// change them. The policy values count too: the account cannot remove them.
    fn needs_seal(root: &Key) -> Result<bool> {
        let no_run = root.open_sub(EXPLORER, false)?.and_then(|k| k.get_dword("NoRun")) == Some(1);
        Ok(super::restricted_unsealed(seal_of(root)?, marked(root)?, our_shell(&shell_of(root)?), no_run))
    }

    /// Protect the settings of an account restricted by an earlier version,
    /// with the program it has now.
    fn seal(root: &Key) -> Result<()> {
        root.create_sub(MARKER)?.set_dword("Restricted", 1)?;
        if our_shell(&shell_of(root)?) || !program_of(root)?.is_empty() {
            let from = root.create_sub(MARKER)?;
            let values = ["Program", "Args", "WorkDir", "Profile"].map(|name| (name, from.get_string(name).unwrap_or_default()));
            let values = values.each_ref().map(|(name, value)| (*name, value.as_str()));
            write_settings(&root.create_sub(PROTECTED)?, &values, |key, name, value| key.set_string(name, value))?;
            set_shell(root)?;
        }
        // Last: until here the launcher reads what it read before.
        root.create_sub(SYSTEM)?.set_dword(SEAL_VALUE, SEAL)
    }

    /// Start the launcher for this account: from the policy place, which the
    /// account cannot write and Windows reads first, and from the usual one,
    /// which earlier versions of the portal know.
    fn set_shell(root: &Key) -> Result<()> {
        root.create_sub(SYSTEM)?.set_string("Shell", &launcher_shell())?;
        root.create_sub(WINLOGON)?.set_string("Shell", &launcher_shell())
    }

    /// Whether a signed-in account has a program set.
    pub fn has_program(name: &str) -> Result<bool> {
        let Some(user) = win::user_info(name)? else { return Ok(false) };
        let root = Key::open(windows_sys::Win32::System::Registry::HKEY_USERS, &user.sid, false)?;
        Ok(match root {
            Some(root) => !program_of(&root)?.is_empty(),
            None => false,
        })
    }

    const MARKER: &str = r"Software\AccessPortal";
    // Windows lets an account read the two policy places of its own settings
    // but not write them, rename them or put others in their place. So what
    // decides the restriction and the program is kept there.
    const PROTECTED: &str = r"Software\Policies\AccessPortal";
    /// Among the policies: [`super::SEAL`] when this version protected them.
    const SEAL_VALUE: &str = "DisableRegistryTools";
    const WINLOGON: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Winlogon";
    const EXPLORER: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
    const SYSTEM: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\System";
    const CMD_POLICY: &str = r"Software\Policies\Microsoft\Windows\System";
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const BLOCKED: [&str; 8] = ["cmd.exe", "powershell.exe", "pwsh.exe", "powershell_ise.exe", "regedit.exe", "mmc.exe", "taskmgr.exe", "wt.exe"];

    /// PowerShell's `-like` for patterns with `*` only: whole string, any case.
    pub fn like(text: &str, pattern: &str) -> bool {
        let (text, pattern) = (text.to_lowercase(), pattern.to_lowercase());
        let parts: Vec<&str> = pattern.split('*').collect();
        if parts.len() == 1 {
            return text == pattern;
        }
        let (first, last) = (parts[0], parts[parts.len() - 1]);
        if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
            return false;
        }
        let mut rest = &text[first.len()..text.len() - last.len()];
        for part in &parts[1..parts.len() - 1] {
            match rest.find(part) {
                Some(i) => rest = &rest[i + part.len()..],
                None => return false,
            }
        }
        true
    }

    /// read, create, app (restricted, with or without a black-screen program)
    /// or full. Returns the mode now in effect, or "missing".
    pub fn mode(action: &str, name: &str, password: Option<&str>, launch: Option<&Launch>) -> Result<String> {
        let elevated = win::is_elevated();
        let mut user = win::user_info(name)?;
        let mut action = action;
        if action == "create" {
            if !elevated {
                bail!("The portal is not running as an administrator, so it cannot create Windows accounts.");
            }
            if user.is_some() {
                bail!("A Windows account named {name} already exists on this computer.");
            }
            if win::group_members(PORTAL_GROUP)?.is_none() {
                bail!("This computer has no '{PORTAL_GROUP}' group yet, so a new account could not sign in over Remote Desktop.");
            }
            win::add_user(name, password.unwrap_or(""), "access-portal RDP user")?;
            if let Err(e) = win::add_to_group(PORTAL_GROUP, name) {
                // Leave nothing half done.
                let _ = win::delete_user(name);
                return Err(e);
            }
            user = win::user_info(name)?;
            action = "app"; // new accounts start restricted
        }
        let Some(user) = user else { return Ok("missing".into()) };
        let sid = user.sid.as_str();
        if !elevated {
            bail!(NOT_ADMIN);
        }
        let is_admin = admin_sids()?.iter().any(|s| s == sid);
        if action == "app" && is_admin {
            // Never lock down an administrator account.
            bail!("{name} is a Windows administrator account; it can't be restricted.");
        }
        // Lean sessions, for accounts the portal manages (see `lean`).
        let managed = !is_admin && portal_sids()?.unwrap_or_default().iter().any(|s| s == sid);

        // Written down before the change: half done still counts as restricted.
        if action == "app" {
            record(sid, "app")?;
        }

        // Never signed in, so nothing has been set: Windows would give a full desktop.
        let signed_in_before = win::has_profile(sid);
        if !signed_in_before && action != "app" {
            if super::may_record(recorded(sid)?.as_deref(), "full", action) {
                record(sid, "full")?;
            }
            return Ok("full".into());
        }
        // The account's settings: already open if it is signed in, else its file.
        let open = || {
            let profile_dir = if signed_in_before {
                win::profile_path(sid).ok_or_else(|| anyhow!("Could not open the settings of {name}."))?
            } else {
                let made = win::create_profile(sid, name)?;
                win::profile_path(sid).unwrap_or(made)
            };
            if action == "app" && signed_in_before {
                // Or the settings below may not open.
                repair_profile(&profile_dir, sid)?;
            }
            Hive::open(sid, &profile_dir)?.ok_or_else(|| anyhow!("Could not open the settings of {name}."))
        };
        let hive = change(action, launch, open, Hive::root)?;
        let root = hive.root();
        if managed && (action == "app" || action == "full") {
            lean(root)?;
        }

        let mode = if says_restricted(root)? { "app" } else { "full" };
        drop(hive);
        if super::may_record(recorded(sid)?.as_deref(), mode, action) {
            record(sid, mode)?;
        }
        Ok(mode.into())
    }

    /// What the account's own settings show. The portal's value among the
    /// policies, and a locked desktop's policies, count too: the account cannot
    /// remove those, whatever it did to its mark and shell.
    fn says_restricted(root: &Key) -> Result<bool> {
        let tools = seal_of(root)?;
        let locked = tools.is_some() && root.open_sub(EXPLORER, false)?.and_then(|k| k.get_dword("NoRun")) == Some(1);
        // Accounts restricted by older versions have the old shell but no marker.
        Ok(tools == Some(SEAL) || locked || marked(root)? || like(&shell_of(root)?, OLD_SHELL))
    }

    /// Put back the rights Windows needs to load a profile; returns what was
    /// wrong. Where the account cannot take them away, nothing is looked at.
    fn repair_profile(dir: &std::path::Path, sid: &str) -> Result<Vec<String>> {
        const FOLDERS: [&str; 4] = ["AppData", r"AppData\Local", r"AppData\Local\Microsoft", r"AppData\Local\Microsoft\Windows"];
        let mut repaired = Vec::new();
        let mut one = |path: std::path::PathBuf| -> Result<()> {
            if win::repair_access(&path, sid)? {
                repaired.push(path.display().to_string());
            }
            Ok(())
        };
        // Top down: each folder before what is in it.
        one(dir.to_path_buf())?;
        for folder in FOLDERS {
            one(dir.join(folder))?;
        }
        for (folder, start) in [(dir.to_path_buf(), "ntuser"), (dir.join(FOLDERS[3]), "usrclass")] {
            let _rights = win::BackupRestore::begin()?;
            for entry in std::fs::read_dir(&folder).with_context(|| format!("reading {}", folder.display()))? {
                let entry = entry?;
                if entry.file_name().to_string_lossy().to_lowercase().starts_with(start) && entry.file_type()?.is_file() {
                    one(entry.path())?;
                }
            }
        }
        if win::repair_settings_rights(sid, dir)? {
            repaired.push("the rights of the account's settings".into());
        }
        Ok(repaired)
    }

    /// See [`super::prepare_sign_in`].
    pub fn prepare_sign_in(name: &str) -> Result<Vec<String>> {
        let mut done = Vec::new();
        // Without administrator rights nothing was set up, and nothing can be.
        if !win::is_elevated() {
            return Ok(done);
        }
        let Some(user) = win::user_info(name)? else { return Ok(done) };
        let sid = user.sid.as_str();
        if builtin(sid) || admin_sids()?.iter().any(|a| a == sid) {
            return Ok(done);
        }
        let record = recorded(sid)?;
        let loaded = live(sid)?;
        if record.as_deref() == Some("full") && loaded != Some(true) {
            return Ok(done);
        }
        // Never signed in: there is no profile to have left anything in.
        if !win::has_profile(sid) {
            return Ok(done);
        }
        let dir = win::profile_path(sid).ok_or_else(|| anyhow!("Could not open the settings of {name}."))?;
        let open = || Hive::open(sid, &dir)?.ok_or_else(|| anyhow!("Could not open the settings of {name}."));
        // An account the record does not know is asked; one that cannot answer
        // is taken to be restricted.
        if record.is_none() && loaded != Some(true) && matches!(open().and_then(|h| says_restricted(h.root())), Ok(false)) {
            return Ok(done);
        }
        for what in repair_profile(&dir, sid)? {
            done.push(format!("Put back the rights Windows needs on {what}"));
        }
        if let Some(to) = win::move_aside(&dir, MANDATORY)? {
            done.push(format!("Moved {MANDATORY} (it would have replaced the account's settings) to {}", to.display()));
        }
        let hive = open()?;
        done.extend(remove_sign_in_commands(hive.root())?);
        drop(hive);
        done.extend(disable_sign_in_tasks(name, sid)?);
        Ok(done)
    }

    /// Take away what would start something beside the program at sign-in.
    fn remove_sign_in_commands(root: &Key) -> Result<Vec<String>> {
        let mut done = Vec::new();
        for (key, value, what) in SIGN_IN_COMMANDS {
            let Some(k) = root.open_sub(key, true)? else { continue };
            if let Some(command) = k.get_string(value) {
                k.delete_value(value)?;
                done.push(format!("Removed {what} the account had set: {command}"));
            }
        }
        Ok(done)
    }

    /// Turn off the account's own scheduled tasks: it can make one that starts
    /// when it signs in. Only tasks that run while it is signed in (the kind it
    /// can make itself); one an administrator gave a stored password stays.
    fn disable_sign_in_tasks(name: &str, sid: &str) -> Result<Vec<String>> {
        let windows = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        let root = windows.join(r"System32\Tasks");
        let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
        let names = [sid.to_string(), format!(r"{computer}\{name}"), name.to_string()];
        let mut found = Vec::new();
        {
            let _rights = win::BackupRestore::begin()?;
            let mut folders = vec![root.clone()];
            while let Some(folder) = folders.pop() {
                for entry in std::fs::read_dir(&folder).with_context(|| format!("reading {}", folder.display()))? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        folders.push(entry.path());
                    } else if let Ok(bytes) = std::fs::read(entry.path()) {
                        let machine = |class: &str| {
                            // The second place is for components of Windows' own packaged apps.
                            [r"SOFTWARE\Classes\CLSID", r"SOFTWARE\Classes\PackagedCom\ClassIndex"].iter().any(|list| {
                                matches!(Key::open(win::HKEY_LOCAL_MACHINE, &format!(r"{list}\{class}"), false), Ok(Some(_)))
                            })
                        };
                        if super::sign_in_task(&super::utf16_text(&bytes), &names, machine) {
                            found.push(entry.path());
                        }
                    }
                }
            }
        }
        let mut done = Vec::new();
        for path in found {
            let task = format!(r"\{}", path.strip_prefix(&root).unwrap_or(&path).display());
            let out = std::process::Command::new(windows.join(r"System32\schtasks.exe"))
                .args(["/Change", "/TN", &task, "/DISABLE"])
                .stdin(std::process::Stdio::null())
                .output()
                .context("running schtasks")?;
            if !out.status.success() {
                bail!("The account's scheduled task {task} could not be turned off.");
            }
            done.push(format!("Turned off the account's scheduled task {task}"));
        }
        Ok(done)
    }

    /// Whether the session Windows has made for the account is a restricted
    /// one; `None` while its settings are not loaded. A temporary profile, or
    /// settings from an NTUSER.MAN, are not.
    pub fn signed_in_restricted(name: &str) -> Result<(Option<bool>, Option<String>)> {
        if !win::is_elevated() {
            return Ok((None, None));
        }
        let Some(user) = win::user_info(name)? else { return Ok((None, None)) };
        let sid = user.sid.as_str();
        if recorded(sid)?.as_deref() != Some("app") {
            return Ok((None, None));
        }
        match live(sid) {
            Ok(None) => Ok((None, None)),
            // Moving it away fails when it is the file in use.
            Ok(Some(true)) => Ok(match win::profile_path(sid).map(|dir| win::move_aside(&dir, MANDATORY)) {
                Some(Ok(Some(to))) => (Some(true), Some(format!("Moved an {MANDATORY} found in the signed-in account to {}", to.display()))),
                Some(Err(e)) => (Some(false), Some(format!("{e:#}"))),
                _ => (Some(true), None),
            }),
            Ok(Some(false)) | Err(_) => Ok((Some(false), None)),
        }
    }

    const MANDATORY: &str = "NTUSER.MAN";
    /// What Windows runs at sign-in for an account without Explorer: the sign-in
    /// script, and what the command prompt runs first (for a .bat program).
    const SIGN_IN_COMMANDS: [(&str, &str, &str); 2] = [
        ("Environment", "UserInitMprLogonScript", "a sign-in script"),
        (r"Software\Microsoft\Command Processor", "AutoRun", "a command-prompt start command"),
    ];

    /// The portal's own note of each account's mode, by SID. Only
    /// administrators can write there.
    const RECORD: &str = r"SOFTWARE\AccessPortal\Accounts";
    /// Set once every account that was here has been written down.
    const FILLED: &str = "filled";

    fn record(sid: &str, mode: &str) -> Result<()> {
        Key::create(win::HKEY_LOCAL_MACHINE, RECORD)?.set_string(sid, mode)
    }

    fn recorded(value: &str) -> Result<Option<String>> {
        Ok(Key::open(win::HKEY_LOCAL_MACHINE, RECORD, false)?.and_then(|k| k.get_string(value)))
    }

    /// The account's own setting, only when it is already open (it is signed
    /// in): its settings file is never loaded for this.
    fn live(sid: &str) -> Result<Option<bool>> {
        let users = windows_sys::Win32::System::Registry::HKEY_USERS;
        match Key::open(users, sid, false)? {
            Some(root) => says_restricted(&root).map(Some),
            None => Ok(None),
        }
    }

    pub fn is_restricted(sid: &str) -> bool {
        let answer = || -> Result<bool> {
            let filled = recorded(FILLED)?.is_some();
            Ok(super::shut_out(filled, recorded(sid)?.as_deref(), live(sid)?))
        };
        answer().unwrap_or_else(|e| {
            tracing::warn!("can't tell whether {sid} is restricted, so it is taken to be: {e:#}");
            true
        })
    }

    pub fn filled() -> Result<bool> {
        Ok(recorded(FILLED)?.is_some())
    }

    pub fn set_filled() -> Result<()> {
        record(FILLED, "1")
    }

    /// Write down one account that was here before there was a record.
    pub fn fill(name: &str) -> Result<()> {
        let Some(user) = win::user_info(name)? else { return Ok(()) };
        if recorded(&user.sid)?.is_some() || admin_sids()?.contains(&user.sid) || !win::has_profile(&user.sid) {
            return Ok(());
        }
        if let Err(e) = mode("read", name, None, None) {
            record(&user.sid, "unknown")?;
            return Err(e);
        }
        Ok(())
    }

    /// The program to set up, checked: it and the launcher are there.
    fn check_launch(action: &str, launch: Option<&Launch>) -> Result<Option<Program>> {
        let Some(launch) = launch.filter(|l| action == "app" && !l.program.is_empty()) else { return Ok(None) };
        let program = resolve_launch(launch)?;
        let launcher = shell_dir().join(LAUNCHER_EXE);
        if !launcher.exists() {
            bail!("The launcher {} is missing.", launcher.display());
        }
        if launcher_shell().encode_utf16().count() > SHELL_LIMIT {
            bail!("The launcher's folder name is too long for Windows: {}", launcher.display());
        }
        Ok(Some(program))
    }

    /// Check, then open the account's settings and change them. Nothing is
    /// opened or touched for a program that isn't there (a typing slip, a
    /// network drive that is away): the account stays exactly as it was.
    fn change<S>(action: &str, launch: Option<&Launch>, open: impl FnOnce() -> Result<S>, root: fn(&S) -> &Key) -> Result<S> {
        let program = check_launch(action, launch)?;
        let settings = open()?;
        apply(root(&settings), action, program.as_ref())?;
        Ok(settings)
    }

    fn apply(root: &Key, action: &str, program: Option<&Program>) -> Result<()> {
        match action {
            "app" => restrict(root, program),
            "full" => {
                remove_shell(root)?;
                unrestrict(root)
            }
            _ => Ok(()),
        }
    }

    /// Take our launcher out of the account's Shell; any other shell stays.
    fn remove_shell(root: &Key) -> Result<()> {
        for key in [WINLOGON, SYSTEM] {
            if let Some(k) = root.open_sub(key, true)? {
                if our_shell(&k.get_string("Shell").unwrap_or_default()) {
                    k.delete_value("Shell")?;
                }
            }
        }
        Ok(())
    }

    /// What a restricted account is to run.
    pub struct Program {
        program: String,
        args: String,
        dir: String,
        profile: String,
    }

    /// Turn an app's program setting into what the launcher starts; an error
    /// when the program (or shortcut) isn't there.
    pub fn resolve_launch(launch: &Launch) -> Result<Program> {
        // A shortcut (such as one Miracle makes for a company folder) is opened
        // here, as administrator, so the account needs no access to wherever the
        // shortcut file lives; its target, arguments and folder are what it runs.
        let mut program = launch.program.trim().trim_matches('"').to_string();
        let mut args = String::new();
        let mut dir = String::new();
        if program.to_lowercase().ends_with(".lnk") {
            if !std::path::Path::new(&program).exists() {
                bail!("The shortcut '{program}' does not exist.");
            }
            (program, args, dir) = win::resolve_shortcut(std::path::Path::new(&program))?;
        }
        if program.is_empty() || !std::path::Path::new(&program).is_file() {
            bail!("The program '{program}' does not exist.");
        }
        let kind = std::path::Path::new(&program).extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
        if !["exe", "com", "bat", "cmd"].contains(&kind.as_str()) {
            bail!("'{program}' is not a program (.exe, .com, .bat or .cmd).");
        }
        for folder in [dir.as_str(), launch.work_dir.as_deref().unwrap_or_default()] {
            if !folder.is_empty() && !std::path::Path::new(folder).is_dir() {
                bail!("The folder '{folder}' does not exist.");
            }
        }
        if dir.is_empty() {
            dir = std::path::Path::new(&program).parent().map(|p| p.display().to_string()).unwrap_or_default();
        }
        // Miracle opens a company folder given as its third argument (what its
        // own "create shortcut" writes), so miracle.exe plus the app's data
        // folder is enough; a shortcut's own arguments win when there are some.
        let profile = launch.profile.clone().unwrap_or_default();
        if let Some(work) = launch.work_dir.as_deref().filter(|w| !w.is_empty()) {
            if profile.eq_ignore_ascii_case("miracle") && args.is_empty() {
                args = format!("02 \"0\" \"{}\"", work.trim_end_matches('\\'));
            }
        }
        Ok(Program { program, args, dir, profile })
    }

    /// Write the launcher's settings, all or none: a new program must never
    /// run with another one's arguments or folder.
    fn write_settings(key: &Key, values: &[(&str, &str)], set: impl Fn(&Key, &str, &str) -> Result<()>) -> Result<()> {
        let before: Vec<_> = values.iter().map(|(name, _)| (*name, key.get_string(name))).collect();
        for (name, value) in values {
            if let Err(e) = set(key, name, value) {
                for (name, old) in before {
                    let restored = match old {
                        Some(old) => key.set_string(name, &old),
                        None => key.delete_value(name),
                    };
                    if let Err(back) = restored {
                        tracing::error!("could not restore {name}: {back:#}");
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    fn restrict(root: &Key, program: Option<&Program>) -> Result<()> {
        root.create_sub(MARKER)?.set_dword("Restricted", 1)?;
        let k = root.create_sub(EXPLORER)?;
        for v in ["NoRun", "NoControlPanel", "NoWinKeys", "NoViewContextMenu", "DisallowRun"] {
            k.set_dword(v, 1)?;
        }
        k.set_dword("NoDrives", 4)?;
        k.set_dword("NoViewOnDrive", 4)?;
        drop(k);
        let k = root.create_sub(&format!(r"{EXPLORER}\DisallowRun"))?;
        for (i, exe) in BLOCKED.iter().enumerate() {
            k.set_string(&(i + 1).to_string(), exe)?;
        }
        drop(k);
        let k = root.create_sub(SYSTEM)?;
        k.set_dword("DisableTaskMgr", 1)?;
        if k.get_dword(SEAL_VALUE) != Some(SEAL) {
            k.set_dword(SEAL_VALUE, 1)?;
        }
        drop(k);
        root.create_sub(CMD_POLICY)?.set_dword("DisableCMD", 2)?;

        // With a program, the account's shell becomes the launcher (black screen,
        // just that program). An account that never had one gets no custom shell:
        // a plain locked desktop. One that had a program and has none now keeps
        // the launcher, which says so and signs out: it never gets a desktop.
        // (Switching to Full desktop ends that.)
        let values = match program {
            Some(p) => Some([("Program", p.program.as_str()), ("Args", &p.args), ("WorkDir", &p.dir), ("Profile", &p.profile)]),
            None => {
                let had = our_shell(&shell_of(root)?) || !program_of(root)?.is_empty();
                if let Some(m) = root.open_sub(MARKER, true)? {
                    for v in ["Program", "Args", "WorkDir", "Profile"] {
                        m.delete_value(v)?;
                    }
                }
                had.then_some([("Program", ""), ("Args", ""), ("WorkDir", ""), ("Profile", "")])
            }
        };
        match values {
            Some(values) => {
                // The account's own copy is for earlier versions of the portal.
                for key in [PROTECTED, MARKER] {
                    if key == PROTECTED || program.is_some() {
                        write_settings(&root.create_sub(key)?, &values, |key, name, value| key.set_string(name, value))?;
                    }
                }
                // After the settings, over the old value: the account is never
                // without a shell.
                set_shell(root)?;
            }
            None => remove_protected(root)?,
        }
        // Last: it says that what is protected is complete.
        root.create_sub(SYSTEM)?.set_dword(SEAL_VALUE, SEAL)
    }

    fn remove_protected(root: &Key) -> Result<()> {
        match root.open_sub(r"Software\Policies", true)? {
            Some(policies) => policies.delete_tree("AccessPortal"),
            None => Ok(()),
        }
    }

    /// Remove exactly what [`restrict`] sets; other settings of the account stay
    /// (the lean-session values too).
    fn unrestrict(root: &Key) -> Result<()> {
        let remove: [(&str, &[&str]); 4] = [
            (MARKER, &["Restricted", "Program", "Args", "WorkDir", "Profile"]),
            (EXPLORER, &["NoRun", "NoControlPanel", "NoWinKeys", "NoViewContextMenu", "DisallowRun", "NoDrives", "NoViewOnDrive"]),
            (SYSTEM, &["DisableTaskMgr", "DisableRegistryTools"]),
            (CMD_POLICY, &["DisableCMD"]),
        ];
        for (path, values) in remove {
            if let Some(k) = root.open_sub(path, true)? {
                for v in values {
                    k.delete_value(v)?;
                }
            }
        }
        if let Some(k) = root.open_sub(EXPLORER, true)? {
            k.delete_tree("DisallowRun")?;
        }
        remove_protected(root)?;
        Ok(())
    }

    /// Lean sessions: a portal account's sign-in skips the programs installed
    /// for every user of the computer (the machine's Run and RunOnce lists:
    /// AnyDesk, the Tailscale tray, OneDrive setup and the like), and OneDrive
    /// doesn't start for it. Sessions start faster and use less memory. Applied
    /// in both modes and never undone by the Full desktop switch.
    fn lean(root: &Key) -> Result<()> {
        let k = root.create_sub(EXPLORER)?;
        k.set_dword("DisableLocalMachineRun", 1)?;
        k.set_dword("DisableLocalMachineRunOnce", 1)?;
        drop(k);
        if let Some(k) = root.open_sub(RUN, true)? {
            k.delete_value("OneDrive")?;
            k.delete_value("OneDriveSetup")?;
        }
        Ok(())
    }


    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;

        /// A scratch copy of an account's settings, removed when dropped.
        struct Scratch(String, Key);
        impl Scratch {
            fn new(name: &str) -> Self {
                let path = format!(r"Software\AccessPortalTest-{name}-{}", std::process::id());
                let key = Key::create(HKEY_CURRENT_USER, &path).unwrap();
                Scratch(path, key)
            }
            fn get(&self, key: &str, value: &str) -> Option<String> {
                self.1.open_sub(key, false).unwrap().and_then(|k| k.get_string(value))
            }
            fn restricted(&self) -> bool {
                self.1.open_sub(SYSTEM, false).unwrap().and_then(|k| k.get_dword("DisableTaskMgr")) == Some(1)
            }
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                if let Ok(Some(software)) = Key::open(HKEY_CURRENT_USER, "Software", true) {
                    let _ = software.delete_tree(self.0.trim_start_matches(r"Software\"));
                }
            }
        }

        fn program(name: &str) -> Program {
            let windows = std::env::var("SystemRoot").unwrap();
            resolve_launch(&Launch { program: format!(r"{windows}\System32\{name}"), ..Default::default() }).unwrap()
        }

        #[test]
        fn a_program_that_is_not_there_is_refused() {
            for path in [r"C:\no\such\program.exe", r"\\no-such-host.invalid\share\program.exe", r"C:\no\such\shortcut.lnk"] {
                let launch = Launch { program: path.into(), ..Default::default() };
                let error = resolve_launch(&launch).err().expect(path).to_string();
                assert!(error.contains("does not exist"), "{error}");
            }
        }

        #[test]
        fn the_shell_value_is_one_windows_runs_and_we_recognise() {
            let shell = launcher_shell();
            assert!(shell.encode_utf16().count() <= SHELL_LIMIT, "{shell}");
            assert!(shell.to_lowercase().contains(r#"\system32\conhost.exe --headless ""#), "{shell}");
            assert!(our_shell(&shell), "{shell}");
        }

        #[test]
        fn desktop_and_program_and_back() {
            let account = Scratch::new("switch");
            let root = &account.1;
            restrict(root, Some(&program("charmap.exe"))).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            assert!(account.get(MARKER, "Program").unwrap().ends_with("charmap.exe"));
            restrict(root, Some(&program("notepad.exe"))).unwrap();
            assert!(account.get(MARKER, "Program").unwrap().ends_with("notepad.exe"));

            remove_shell(root).unwrap();
            unrestrict(root).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), None);
            assert_eq!(account.get(MARKER, "Program"), None);
            assert!(!account.restricted());

            restrict(root, Some(&program("charmap.exe"))).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            assert!(account.restricted());

            // The program taken away: the launcher stays, never a desktop.
            restrict(root, None).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            assert_eq!(account.get(MARKER, "Program"), None);
            assert!(account.restricted());
        }

        #[test]
        fn a_refused_program_leaves_the_account_as_it_was() {
            let account = Scratch::new("refused");
            let windows = std::env::var("SystemRoot").unwrap();
            let charmap = format!(r"{windows}\System32\charmap.exe");
            let opened = std::cell::Cell::new(0);
            let set_up = |program: &str, work_dir: Option<&str>| {
                let launch = Launch { program: program.into(), work_dir: work_dir.map(str::to_owned), ..Default::default() };
                let open = || {
                    opened.set(opened.get() + 1);
                    Ok(&account.1)
                };
                change("app", Some(&launch), open, |key| *key).map(|_| ())
            };
            let settings = || (account.get(WINLOGON, "Shell"), account.get(MARKER, "Program"), account.restricted());
            let refused = [r"C:\no\such\program.exe", r"C:\Windows", r"C:\Windows\win.ini"];
            // Never restricted: nothing is opened or written.
            for bad in refused {
                assert!(set_up(bad, None).is_err(), "{bad}");
            }
            assert!(set_up(&charmap, Some(r"C:\no\such\folder")).is_err());
            assert_eq!((opened.get(), settings()), (0, (None, None, false)));
            // Set up, then a slip: the old program stays.
            set_up(&charmap, None).unwrap();
            let before = settings();
            assert!(set_up(refused[0], None).is_err());
            assert_eq!((opened.get(), settings()), (1, before));
        }

        #[test]
        fn a_folder_with_spaces_other_letters_and_a_last_backslash() {
            let folder = std::env::temp_dir().join(format!("ap કંપની 1 {}", std::process::id()));
            std::fs::create_dir_all(&folder).unwrap();
            let work = format!(r"{}\", folder.display());
            let windows = std::env::var("SystemRoot").unwrap();
            let launch = Launch {
                program: format!(r#" "{windows}\System32\charmap.exe" "#),
                work_dir: Some(work),
                profile: Some("miracle".into()),
            };
            let program = resolve_launch(&launch).unwrap();
            assert_eq!(program.args, format!("02 \"0\" \"{}\"", folder.display()));
            std::fs::remove_dir_all(folder).unwrap();
        }

        #[test]
        fn an_account_that_lost_its_program_keeps_the_launcher() {
            let account = Scratch::new("lost");
            let root = &account.1;
            restrict(root, Some(&program("charmap.exe"))).unwrap();
            apply(root, "app", None).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            assert_eq!(account.get(MARKER, "Program"), None);
            assert!(account.restricted());
            // And again: still no desktop.
            apply(root, "app", None).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            // A full desktop ends it; restricting then is a locked desktop.
            apply(root, "full", None).unwrap();
            apply(root, "app", None).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell"), None);
            assert!(account.restricted());
        }

        #[test]
        fn only_this_portals_old_launchers_are_moved() {
            let account = Scratch::new("move");
            let root = &account.1;
            let shell = root.create_sub(WINLOGON).unwrap();
            let script = format!(r#"wscript.exe //B "{}""#, old_shell_dir().join(SCRIPT_LAUNCHER).display());
            let program_data = format!(r#"C:\Windows\System32\conhost.exe --headless "{}""#, old_shell_dir().join(LAUNCHER_EXE).display());
            for old in [script, program_data] {
                shell.set_string("Shell", &old).unwrap();
                assert!(move_shell(root).unwrap(), "{old}");
                assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
                assert_eq!(root.open_sub(MARKER, false).unwrap().and_then(|k| k.get_dword("Restricted")), Some(1));
            }
            for other in ["explorer.exe", r#"wscript.exe "D:\other\app-shell.vbs""#, launcher_shell().as_str()] {
                shell.set_string("Shell", other).unwrap();
                assert!(!move_shell(root).unwrap(), "{other}");
                assert_eq!(account.get(WINLOGON, "Shell").as_deref(), Some(other));
            }
        }

        /// Where Windows looks first for the shell, and the protected copy.
        fn protected(account: &Scratch) -> (Option<String>, Option<String>, Option<u32>) {
            let seal = account.1.open_sub(SYSTEM, false).unwrap().and_then(|k| k.get_dword(SEAL_VALUE));
            (account.get(SYSTEM, "Shell"), account.get(PROTECTED, "Program"), seal)
        }

        #[test]
        fn what_decides_is_kept_among_the_policies() {
            let account = Scratch::new("protected");
            let root = &account.1;
            restrict(root, Some(&program("charmap.exe"))).unwrap();
            let (shell, stored, seal) = protected(&account);
            assert_eq!(shell, Some(launcher_shell()));
            assert!(stored.unwrap().ends_with("charmap.exe"));
            assert_eq!(seal, Some(SEAL));
            // The account's own copy changed: the protected one still counts.
            root.create_sub(MARKER).unwrap().set_string("Program", "other.exe").unwrap();
            assert!(program_of(root).unwrap().ends_with("charmap.exe"));
            // The program taken away: the launcher stays in both places.
            apply(root, "app", None).unwrap();
            assert_eq!(protected(&account), (Some(launcher_shell()), Some(String::new()), Some(SEAL)));
            // A full desktop removes all of it.
            apply(root, "full", None).unwrap();
            assert_eq!(protected(&account), (None, None, None));
            assert_eq!(account.get(WINLOGON, "Shell"), None);
            // A locked desktop: nothing to start, the policies are sealed.
            apply(root, "app", None).unwrap();
            assert_eq!(protected(&account), (None, None, Some(SEAL)));
        }

        #[test]
        fn an_account_of_an_earlier_version_is_protected_with_its_program() {
            let account = Scratch::new("seal");
            let root = &account.1;
            // Never restricted: left alone.
            assert!(!needs_seal(root).unwrap());
            restrict(root, Some(&program("charmap.exe"))).unwrap();
            // As an earlier version left it.
            let earlier = |root: &Key| {
                root.create_sub(SYSTEM).unwrap().delete_value("Shell").unwrap();
                root.create_sub(SYSTEM).unwrap().set_dword(SEAL_VALUE, 1).unwrap();
                remove_protected(root).unwrap();
            };
            earlier(root);
            // Even with its own mark and shell already removed by the account.
            root.create_sub(MARKER).unwrap().delete_value("Restricted").unwrap();
            root.create_sub(WINLOGON).unwrap().set_string("Shell", "other.exe").unwrap();
            assert!(needs_seal(root).unwrap());
            seal(root).unwrap();
            let (shell, stored, value) = protected(&account);
            assert_eq!(shell, Some(launcher_shell()));
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            assert!(stored.unwrap().ends_with("charmap.exe"));
            assert_eq!(value, Some(SEAL));
            assert!(!needs_seal(root).unwrap());

            // A locked desktop gets no launcher.
            apply(root, "full", None).unwrap();
            apply(root, "app", None).unwrap();
            earlier(root);
            seal(root).unwrap();
            assert_eq!(protected(&account), (None, None, Some(SEAL)));
            assert_eq!(account.get(WINLOGON, "Shell"), None);
        }

        /// What the record of restricted accounts, and so the backup folder's
        /// check, goes by: an account cannot make itself read as full.
        #[test]
        fn removing_what_it_can_leaves_an_account_restricted() {
            let account = Scratch::new("reads");
            let root = &account.1;
            let remove_own = || {
                root.create_sub(MARKER).unwrap().delete_value("Restricted").unwrap();
                root.create_sub(WINLOGON).unwrap().delete_value("Shell").unwrap();
            };
            assert!(!says_restricted(root).unwrap());
            restrict(root, Some(&program("charmap.exe"))).unwrap();
            remove_own();
            assert!(says_restricted(root).unwrap());
            // Restricted by an earlier version, not yet protected.
            root.create_sub(SYSTEM).unwrap().set_dword(SEAL_VALUE, 1).unwrap();
            assert!(says_restricted(root).unwrap());
            apply(root, "full", None).unwrap();
            assert!(!says_restricted(root).unwrap());
        }

        fn folder(name: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!("ap-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn cmd(line: &str) -> String {
            use std::os::windows::process::CommandExt;
            let out = std::process::Command::new("cmd.exe").raw_arg(format!("/c {line}")).output().unwrap();
            assert!(out.status.success(), "{line}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        #[test]
        fn what_would_replace_the_settings_is_moved_aside_and_no_link_is_followed() {
            let dir = folder("aside");
            let (profile, outside) = (dir.join("profile"), dir.join("outside"));
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("keep.txt"), "theirs").unwrap();
            let man = profile.join("NTUSER.MAN");
            assert_eq!(win::move_aside(&profile, "NTUSER.MAN").unwrap(), None);

            // A file the account has closed to everyone.
            std::fs::write(&man, "one").unwrap();
            cmd(&format!(r#"icacls "{}" /inheritance:r /deny *S-1-1-0:(F)"#, man.display()));
            assert_eq!(win::move_aside(&profile, "NTUSER.MAN").unwrap(), Some(profile.join("NTUSER.MAN.removed-1")));

            // A folder, and the first name taken: nothing is written over.
            std::fs::create_dir(&man).unwrap();
            assert_eq!(win::move_aside(&profile, "NTUSER.MAN").unwrap(), Some(profile.join("NTUSER.MAN.removed-2")));
            assert!(profile.join("NTUSER.MAN.removed-1").is_file());

            // A link: the link moves, what it points at stays.
            cmd(&format!(r#"mklink /J "{}" "{}""#, man.display(), outside.display()));
            assert_eq!(win::move_aside(&profile, "NTUSER.MAN").unwrap(), Some(profile.join("NTUSER.MAN.removed-3")));
            assert_eq!(std::fs::read_to_string(outside.join("keep.txt")).unwrap(), "theirs");
            assert!(!man.exists());

            // A profile folder that is itself a link is not worked in.
            let linked = dir.join("linked");
            cmd(&format!(r#"mklink /J "{}" "{}""#, linked.display(), outside.display()));
            std::fs::write(outside.join("NTUSER.MAN"), "x").unwrap();
            assert!(win::move_aside(&linked, "NTUSER.MAN").is_err());
            assert!(outside.join("NTUSER.MAN").exists());
            cmd(&format!(r#"rmdir "{}" & rmdir "{}""#, linked.display(), profile.join("NTUSER.MAN.removed-3").display()));
            cmd(&format!(r#"icacls "{}" /reset"#, profile.join("NTUSER.MAN.removed-1").display()));
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn rights_taken_off_a_settings_file_are_put_back() {
            let dir = folder("rights");
            let me = win::my_sid().unwrap();
            let file = dir.join("NTUSER.DAT");
            std::fs::write(&file, "settings").unwrap();
            assert!(!win::repair_access(&file, &me).unwrap());
            assert!(!win::repair_access(&dir.join("missing"), &me).unwrap());

            let path = file.display().to_string();
            cmd(&format!(r#"attrib +r +h "{path}""#));
            cmd(&format!(r#"icacls "{path}" /inheritance:r /grant:r *S-1-1-0:(R)"#));
            cmd(&format!(r#"icacls "{path}" /deny *S-1-5-18:(F) *S-1-5-32-544:(F)"#));
            assert!(std::fs::read_to_string(&file).is_err());
            assert!(win::repair_access(&file, &me).unwrap());
            assert!(!std::fs::metadata(&file).unwrap().permissions().readonly());
            let now = cmd(&format!(r#"icacls "{path}""#));
            assert!(now.contains(r"NT AUTHORITY\SYSTEM:(F)") && !now.contains("(N)") && !now.contains("DENY"), "{now}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "settings");
            assert!(!win::repair_access(&file, &me).unwrap());
            cmd(&format!(r#"attrib -h "{path}""#));
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn rights_taken_off_the_settings_key_are_put_back() {
            let account = Scratch::new("acl");
            let path = format!(r"{}\Under", account.0);
            account.1.create_sub("Under").unwrap();
            let me = win::my_sid().unwrap();
            let users = windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;
            win::repair_key_access(users, &account.0, &me).unwrap();
            assert!(!win::repair_key_access(users, &account.0, &me).unwrap());
            let script = format!(
                "$k=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('{}','ReadWriteSubTree','ChangePermissions,ReadPermissions');\
                 $a=$k.GetAccessControl('Access');\
                 $a.AddAccessRule((New-Object Security.AccessControl.RegistryAccessRule((New-Object Security.Principal.SecurityIdentifier('S-1-5-18')),'FullControl','ContainerInherit','None','Deny')));\
                 $k.SetAccessControl($a)",
                account.0
            );
            let run = |script: &str| {
                let out = std::process::Command::new("powershell.exe").args(["-NoProfile", "-Command", script]).output().unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            run(&script);
            let denied = |key: &str| run(&format!("(Get-Acl 'HKCU:\\{key}').Sddl")).contains("(D;");
            assert!(denied(&account.0) && denied(&path));
            assert!(win::repair_key_access(users, &account.0, &me).unwrap());
            assert!(!denied(&account.0) && !denied(&path), "the keys below follow");
        }

        #[test]
        fn sign_in_commands_are_removed_and_nothing_else() {
            let account = Scratch::new("script");
            let environment = account.1.create_sub("Environment").unwrap();
            environment.set_string("UserInitMprLogonScript", "explorer.exe").unwrap();
            environment.set_string("Path", r"C:\Tools").unwrap();
            account.1.create_sub(r"Software\Microsoft\Command Processor").unwrap().set_string("AutoRun", "explorer.exe").unwrap();
            assert_eq!(remove_sign_in_commands(&account.1).unwrap().len(), 2);
            assert_eq!(account.get("Environment", "UserInitMprLogonScript"), None);
            assert_eq!(account.get("Environment", "Path").as_deref(), Some(r"C:\Tools"));
            assert!(remove_sign_in_commands(&account.1).unwrap().is_empty());
        }

        #[test]
        fn a_shell_that_is_not_ours_is_left_on_a_locked_desktop() {
            let account = Scratch::new("foreign");
            account.1.create_sub(WINLOGON).unwrap().set_string("Shell", "other.exe").unwrap();
            restrict(&account.1, None).unwrap();
            assert_eq!(account.get(WINLOGON, "Shell").as_deref(), Some("other.exe"));
        }

        #[test]
        fn settings_are_written_all_or_none() {
            let account = Scratch::new("undo");
            let key = account.1.create_sub(MARKER).unwrap();
            key.set_string("Program", "old.exe").unwrap();
            key.set_string("Args", "old").unwrap();
            let result = write_settings(&key, &[("Program", "new.exe"), ("Args", "new"), ("WorkDir", "new"), ("Profile", "new")], |key, name, value| {
                if name == "WorkDir" {
                    bail!("the registry refused");
                }
                key.set_string(name, value)
            });
            assert!(result.is_err());
            assert_eq!(key.get_string("Program").as_deref(), Some("old.exe"));
            assert_eq!(key.get_string("Args").as_deref(), Some("old"));
            assert_eq!(key.get_string("WorkDir"), None);
        }
    }
}

// ---------------------------------------------------------------------------
// This computer's Remote Desktop settings
// ---------------------------------------------------------------------------

/// Remote Desktop settings the portal's sessions are tuned for, applied to this
/// machine on start (needs administrator rights; skipped otherwise):
///
/// - encode Windows' H.264 on the graphics card when there is one;
/// - render sessions on the graphics card instead of in software;
/// - let sessions run at 60 frames a second (Windows' default is 30);
/// - skip the privacy-settings screen a new account sees at its first sign-in;
/// - show the last signed-in account at the Windows sign-in screen (not "Other user").
///
/// Already-open sessions keep their old setup until their user signs out; the
/// frame rate applies once the Remote Desktop service restarts (a reboot).
pub fn tune_remote_desktop() {
    #[cfg(windows)]
    {
        let settings = [
            (r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services", "AVCHardwareEncodePreferred", 1u32),
            (r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services", "bEnumerateHWBeforeSW", 1),
            (r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations", "DWMFRAMEINTERVAL", 15),
            // New accounts would otherwise start with Windows' privacy-settings screen.
            (r"SOFTWARE\Policies\Microsoft\Windows\OOBE", "DisablePrivacyExperience", 1),
            // Let sessions use the user's microphone and camera, and play sound.
            (r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services", "fDisableAudioCapture", 0),
            (r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services", "fDisableCam", 0),
            (r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services", "fDisableCameraRedir", 0),
            // Show the last signed-in account on the sign-in screen instead of
            // a blank "Other user" box asking for a name. Only changes what the
            // screen shows: no automatic sign-in, no account or RDP changes.
            (r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System", "dontdisplaylastusername", 0),
        ];
        for (key, name, value) in settings {
            if set_machine_dword(key, name, value) {
                tracing::info!("remote desktop tuned: {name} = {value}");
            }
        }
    }
}

/// Set a DWORD under HKEY_LOCAL_MACHINE unless it already has that value.
/// Returns whether it was changed.
#[cfg(windows)]
fn set_machine_dword(key: &str, name: &str, value: u32) -> bool {
    use crate::win::{Key, HKEY_LOCAL_MACHINE};
    let current = Key::open(HKEY_LOCAL_MACHINE, key, false).ok().flatten().and_then(|k| k.get_dword(name));
    if current == Some(value) {
        return false;
    }
    match Key::create(HKEY_LOCAL_MACHINE, key).and_then(|k| k.set_dword(name, value)) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("could not set {name} (the portal needs administrator rights for this): {e:#}");
            false
        }
    }
}

/// For a session that must not be used: nobody looks at it from this moment,
/// and then it is signed out, which takes Windows a while for a new desktop.
pub fn end_at_once_blocking(win_username: &str) -> usize {
    #[cfg(windows)]
    for session in crate::win::sessions() {
        if session.user.eq_ignore_ascii_case(win_username) {
            crate::win::disconnect(session.id);
        }
    }
    sign_out_blocking(win_username)
}

/// Sign a Windows account out of every session it has on this machine: its
/// apps close (unsaved work is lost). Returns how many sessions were signed out.
pub fn sign_out_blocking(win_username: &str) -> usize {
    #[cfg(windows)]
    {
        let ids: Vec<u32> = crate::win::sessions()
            .into_iter()
            .filter(|s| s.user.eq_ignore_ascii_case(win_username))
            .map(|s| s.id)
            .collect();
        let n = ids.into_iter().filter(|&id| crate::win::log_off(id, true)).count();
        tracing::info!("signed {win_username} out of Windows ({n} session(s))");
        n
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        0
    }
}

/// The black-screen launcher, set as a restricted account's shell (see
/// launcher/main.rs, built by build.rs). It starts the account's program,
/// watches for the portal's close request and runs app-close.ps1 when one comes,
/// and signs the session out once the program has closed.
#[cfg_attr(not(windows), allow(dead_code))]
const LAUNCHER_EXE: &str = "access-portal-shell.exe";
#[cfg(windows)]
const LAUNCHER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/access-portal-shell.exe"));
/// The VBScript launcher of earlier versions.
#[cfg_attr(not(windows), allow(dead_code))]
const SCRIPT_LAUNCHER: &str = "app-shell.vbs";

/// Closes the program the way a person would, so it shuts down cleanly (an
/// accounting program killed with its tables open can corrupt them). If the
/// program is still running afterwards it has unsaved work open, and it is left
/// alone. Per profile:
///
/// - generic: one close request (WM_CLOSE), like clicking the window's X. A
///   program that asks "save changes?" keeps waiting, so it counts as busy.
/// - miracle (tested on Miracle 9.0): Esc closes lists and reports; on a form
///   with unsaved changes it only asks "Exit without save?" and a second Esc
///   answers No, so unsaved work is never thrown away. Then the close request,
///   and one more Esc skips Miracle's backup-on-exit question (or dismisses
///   "can't close while windows are open"). Enter is never sent: it is the only
///   key that could confirm discarding work.
const CLOSER_PS1: &str = r##"param([int]$ProcessId, [string]$AppProfile = 'generic')
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class ApClose {
  delegate bool EP(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EP cb, IntPtr l);
  [DllImport("user32.dll")] static extern int GetWindowThreadProcessId(IntPtr h, out int p);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  public static IntPtr MainOf(int pid) {
    IntPtr f = IntPtr.Zero;
    EnumWindows((h, l) => { int p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) { f = h; return false; } return true; }, IntPtr.Zero);
    return f;
  }
  public static void Esc(IntPtr h) {
    PostMessage(h, 0x100, (IntPtr)0x1B, (IntPtr)1);
    PostMessage(h, 0x101, (IntPtr)0x1B, (IntPtr)unchecked((int)0xC0000001));
  }
}
"@
$h = [ApClose]::MainOf($ProcessId)
if ($h -eq [IntPtr]::Zero) { exit 1 }
if ($AppProfile -eq 'miracle') {
  for ($i = 0; $i -lt 6; $i++) { [ApClose]::Esc($h); Start-Sleep -Milliseconds 800 }
  $h = [ApClose]::MainOf($ProcessId)
  if ($h -eq [IntPtr]::Zero) { exit 0 }
  [void][ApClose]::PostMessage($h, 0x10, [IntPtr]::Zero, [IntPtr]::Zero)
  Start-Sleep -Milliseconds 1500
  [ApClose]::Esc($h)
} else {
  [void][ApClose]::PostMessage($h, 0x10, [IntPtr]::Zero, [IntPtr]::Zero)
}"##;

/// The folder holding the launcher, under Program Files: ordinary users can't
/// create anything there, and application rules allow programs to run from it.
fn shell_dir() -> std::path::PathBuf {
    std::env::var_os("ProgramFiles")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| r"C:\Program Files".into())
        .join("AccessPortal")
        .join("Shell")
}

/// Whether what was just seen may be written down. A restriction on record is
/// only lifted by an administrator giving the full desktop: an account that
/// merely reads as full may have removed its own mark.
#[cfg_attr(not(windows), allow(dead_code))]
fn may_record(recorded: Option<&str>, seen: &str, action: &str) -> bool {
    !(seen == "full" && action != "full" && recorded == Some("app"))
}

/// Runs `one` for every account, also after one failed. True when none did, so
/// the record is complete.
#[cfg_attr(not(windows), allow(dead_code))]
async fn every_account<F: std::future::Future<Output = Result<()>>>(names: Vec<String>, mut one: impl FnMut(String) -> F) -> bool {
    let mut all = true;
    for name in names {
        if let Err(e) = one(name.clone()).await {
            all = false;
            tracing::warn!("noting whether {name} is restricted: {e:#}");
        }
    }
    all
}

/// Whether an account is to be treated as restricted to one program, from the
/// portal's record of it and, when it is signed in, its own setting. Until
/// the record is complete, an account it lacks cannot be told, so it counts.
#[cfg_attr(not(windows), allow(dead_code))]
fn shut_out(filled: bool, record: Option<&str>, live: Option<bool>) -> bool {
    if live == Some(true) {
        return true;
    }
    match record {
        Some(mode) => mode != "full",
        None => !filled && live.is_none(),
    }
}

#[cfg(windows)]
pub(crate) fn is_restricted(sid: &str) -> bool {
    imp::is_restricted(sid)
}

/// Run once, at start: write down the accounts restricted (or not) before the
/// portal kept a record. This is the one time their settings are opened for it.
pub async fn fill_account_record() {
    #[cfg(windows)]
    {
        if !crate::win::is_elevated() || imp::filled().unwrap_or(false) {
            return;
        }
        let names = match blocking(crate::win::user_names).await.and_then(|r| r) {
            Ok(names) => names,
            Err(e) => return tracing::warn!("noting which accounts are restricted: {e:#}"),
        };
        let complete = every_account(names, |name| async move {
            let _one_at_a_time = lock_account(&name).await;
            blocking(move || imp::fill(&name)).await.and_then(|r| r)
        })
        .await;
        // Not complete: an account without a record goes on counting as
        // restricted, and the next start tries those again.
        if !complete {
            return;
        }
        if let Err(e) = imp::set_filled() {
            tracing::warn!("noting which accounts are restricted: {e:#}");
        }
    }
}

/// Whether an account's settings are still to be protected. `seal` is the
/// portal's value among the policies ([`SEAL`] once done): with `no_run` it
/// shows a restriction even after the account removed its own mark and shell.
#[cfg_attr(not(windows), allow(dead_code))]
fn restricted_unsealed(seal: Option<u32>, marked: bool, our_shell: bool, no_run: bool) -> bool {
    seal != Some(SEAL) && (marked || our_shell || (seal.is_some() && no_run))
}

/// This version of the portal protected the settings: 2 also stops
/// `regedit /s`, and an earlier version writes 1 or removes the value, which
/// gives it the account back (the launcher reads this too).
#[cfg_attr(not(windows), allow(dead_code))]
const SEAL: u32 = 2;

/// Where earlier versions put their launcher. Sessions still running one watch
/// for close requests there, and accounts may still point at it.
fn old_shell_dir() -> std::path::PathBuf {
    std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| r"C:\ProgramData".into())
        .join("AccessPortal-Shell")
}

/// What an account moved to this launcher is remembered by.
#[cfg(windows)]
const MOVED: &str = "accounts-protected";

/// Whether this portal could have put the launcher there: it runs as an
/// administrator, or the launcher is there.
pub fn can_install_launcher() -> bool {
    #[cfg(windows)]
    {
        crate::win::is_elevated() || shell_dir().join(LAUNCHER_EXE).exists()
    }
    #[cfg(not(windows))]
    false
}

/// The argument with which the launcher does nothing and exits at once.
#[cfg(windows)]
const SELF_CHECK: &str = "--self-check";

/// Make sure the launcher can be started before a program account connects:
/// it is there, it is ours, users may run it and it starts. One that fails is
/// installed again, once. A good answer is remembered for a short while.
pub async fn launcher_ready() -> Result<()> {
    #[cfg(windows)]
    {
        blocking(|| {
            // Whoever may change the folder above could swap the whole folder.
            let dir = shell_dir();
            ready_in(&dir, LAUNCHER, dir.parent(), install_launcher_files)
        })
        .await?
    }
    #[cfg(not(windows))]
    Ok(())
}

#[cfg(windows)]
fn ready_in(
    dir: &std::path::Path,
    bytes: &[u8],
    above: Option<&std::path::Path>,
    reinstall: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::time::{Instant, SystemTime};
    type Good = (std::path::PathBuf, Instant, u64, SystemTime);
    static GOOD: std::sync::Mutex<Option<Good>> = std::sync::Mutex::new(None);
    const REMEMBERED: std::time::Duration = std::time::Duration::from_secs(30);
    let exe = dir.join(LAUNCHER_EXE);
    let stamp = || std::fs::metadata(&exe).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
    // Permissions don't change a file's time, so they are read every time.
    let runnable = || {
        let admins_only = |path: &std::path::Path| crate::win::access(path).is_some_and(|a| a.admins_only);
        crate::win::access(&exe).is_some_and(|a| a.admins_only && a.users_run)
            && admins_only(dir)
            && above.is_none_or(admins_only)
            && admins_only(&dir.join("app-close.ps1"))
            && admins_only(&dir.join("close"))
    };
    let good = GOOD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let (Some((path, at, len, modified)), Some(now)) = (good, stamp()) {
        if path == exe && at.elapsed() < REMEMBERED && (len, modified) == now && runnable() {
            return Ok(());
        }
    }
    let verify = || -> Result<()> {
        // Compared first: a file that isn't ours is never run.
        if !std::fs::read(&exe).with_context(|| format!("reading {}", exe.display()))?.eq(bytes) {
            bail!("{} is not this version's launcher", exe.display());
        }
        if !dir.join("app-close.ps1").exists() {
            bail!("the launcher's closer is missing");
        }
        if !runnable() {
            bail!("the permissions of {} are not as the portal sets them", exe.display());
        }
        self_check(&exe)
    };
    if let Err(first) = verify() {
        tracing::warn!("the launcher failed its check ({first:#}); installing it again");
        reinstall()?;
        verify()?;
    }
    let found = stamp().map(|(len, modified)| (exe.clone(), Instant::now(), len, modified));
    *GOOD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = found;
    Ok(())
}

/// Start the launcher with [`SELF_CHECK`]: an antivirus that blocks it shows up
/// here.
#[cfg(windows)]
fn self_check(exe: &std::path::Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    let mut child = std::process::Command::new(exe)
        .arg(SELF_CHECK)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("{} did not start properly ({status})", exe.display());
            }
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            bail!("{} did not answer its check", exe.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Write the launcher, its closer and the close-request folder. Users may read
/// and run them but never change them.
#[cfg(windows)]
fn install_launcher_files() -> Result<()> {
    let dir = shell_dir();
    let above = dir.parent().context("the launcher has no folder")?;
    std::fs::create_dir_all(above).with_context(|| format!("creating {}", above.display()))?;
    crate::win::protect(above)?;
    install_into(&dir, LAUNCHER, crate::win::protect)
}

/// One installation at a time: accounts are set up in parallel, and two of them
/// replacing the launcher together could leave none.
#[cfg(any(windows, test))]
fn install_into(dir: &std::path::Path, launcher: &[u8], protect: impl Fn(&std::path::Path) -> Result<()>) -> Result<()> {
    static INSTALLING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = INSTALLING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // The folder first: what is then made inside it is already protected.
    protect(dir)?;
    std::fs::create_dir_all(dir.join("close")).with_context(|| format!("creating {}", dir.display()))?;
    protect(&dir.join("close"))?;
    let crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
    replace_program(&dir.join(LAUNCHER_EXE), launcher, |from, to| std::fs::rename(from, to)).context("writing the launcher")?;
    std::fs::write(dir.join("app-close.ps1"), crlf(CLOSER_PS1)).context("writing the launcher's closer")?;
    // Entries set on a file itself (a deny, or a right for somebody) go too.
    protect(&dir.join(LAUNCHER_EXE))?;
    protect(&dir.join("app-close.ps1"))?;
    Ok(())
}

/// Put a program in place, also while its old version is running: Windows lets
/// a running program be renamed but not overwritten. If the new one can't be
/// put there, the old one is put back. Old copies are removed once the program
/// is in place and nobody runs them (at this or a later update).
#[cfg(any(windows, test))]
fn replace_program(
    path: &std::path::Path,
    bytes: &[u8],
    rename: impl Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Result<()> {
    let once = &rename;
    // An antivirus may hold a file that was just written for a moment.
    let rename = |from: &std::path::Path, to: &std::path::Path| {
        for _ in 0..4 {
            if rename(from, to).is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        rename(from, to)
    };
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
    let dir = path.parent().context("the launcher has no folder")?;
    let prefix = format!("{stem}.old-");
    let old_copies = || -> Result<Vec<std::path::PathBuf>> {
        let mut copies: Vec<_> = std::fs::read_dir(dir)?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect();
        copies.sort(); // named by time: the newest is last
        Ok(copies)
    };
    // An update that stopped half way left no program: put the last one back.
    if !path.exists() {
        if let Some(last) = old_copies()?.pop() {
            rename(&last, path).context("putting the previous version back")?;
        }
    }
    if !std::fs::read(path).is_ok_and(|old| old == bytes) {
        let new = path.with_extension("new");
        std::fs::write(&new, bytes)?;
        // In one step where Windows allows it, so a sign-in never finds no
        // launcher: a launcher that isn't running is simply replaced, and a
        // running one keeps a second name, so its first can be taken over.
        if path.exists() {
            if once(&new, path).is_ok() {
                remove_copies(old_copies()?);
                return Ok(());
            }
            let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            let kept = dir.join(format!("{prefix}{at}.exe"));
            if std::fs::hard_link(path, &kept).is_ok() && once(&new, path).is_ok() {
                remove_copies(old_copies()?);
                return Ok(());
            }
            let _ = std::fs::remove_file(&kept);
        }
        let mut aside = None;
        if path.exists() {
            let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            let old = dir.join(format!("{prefix}{at}.exe"));
            rename(path, &old)?;
            aside = Some(old);
        }
        if let Err(e) = rename(&new, path) {
            if let Some(old) = aside {
                if let Err(back) = rename(&old, path) {
                    tracing::error!("could not put the previous launcher back from {}: {back}", old.display());
                }
            }
            return Err(e.into());
        }
    }
    remove_copies(old_copies()?);
    Ok(())
}

#[cfg(any(windows, test))]
fn remove_copies(copies: Vec<std::path::PathBuf>) {
    for copy in copies {
        let _ = std::fs::remove_file(copy); // fails while it runs
    }
}

/// Run at start: where an earlier version installed its launcher (the VBScript
/// one, or this program under ProgramData), install the launcher and move the
/// accounts over. The old files stay: an account that wasn't looked at may
/// still point at them. Only accounts the portal manages are looked at: members
/// of its group, and `portal_accounts` (the ones its users sign in as).
/// Also protects the settings of accounts restricted by an earlier version, and
/// returns those it could not do that for, each with why.
pub async fn update_launcher(portal_accounts: Vec<String>) -> Vec<(String, String)> {
    let mut failed = Vec::new();
    #[cfg(windows)]
    {
        if !(old_shell_dir().exists() || shell_dir().exists()) || !crate::win::is_elevated() {
            return failed;
        }
        if let Err(e) = blocking(install_launcher_files).await.and_then(|r| r) {
            tracing::warn!("updating the launcher: {e:#}");
            return failed;
        }
        // Once they have all moved, their settings are not opened again, unless
        // an older version has been here since (it writes its script anew).
        let moved = shell_dir().join(MOVED);
        let written = |path: std::path::PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let script = written(old_shell_dir().join(SCRIPT_LAUNCHER));
        if written(moved.clone()).is_some_and(|at| script.is_none_or(|s| s < at)) {
            return failed;
        }
        let names = match blocking(crate::win::user_names).await.and_then(|r| r) {
            Ok(names) => names,
            Err(e) => {
                tracing::warn!("moving accounts to the new launcher: {e:#}");
                return failed;
            }
        };
        for name in names {
            let _one_at_a_time = lock_account(&name).await;
            let who = name.clone();
            let used = portal_accounts.iter().any(|a| a.eq_ignore_ascii_case(&name));
            match blocking(move || imp::move_to_launcher(&who, used)).await.and_then(|r| r) {
                Ok(true) => tracing::info!("moved {name} to the new launcher"),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!("protecting the restriction of {name}: {e:#}");
                    failed.push((name, format!("{e:#}")));
                }
            }
        }
        // A failed account is tried again at the next start.
        if failed.is_empty() {
            if let Err(e) = std::fs::write(&moved, "") {
                tracing::warn!("noting that the accounts have moved: {e}");
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (portal_accounts, &mut failed);
    failed
}

#[cfg(windows)]
fn runs_script_launcher(pid: u32, exe: &str) -> bool {
    exe.eq_ignore_ascii_case("wscript.exe")
        && crate::win::command_line(pid).is_none_or(|line| line.to_lowercase().contains(SCRIPT_LAUNCHER))
}

/// How a safe close of a user's black-screen program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeClose {
    /// The account has no Windows session.
    NoSession,
    /// The program closed itself cleanly and the session ended.
    Closed,
    /// The program is still open: it has unsaved work (it refuses to close).
    Busy,
    /// The session isn't a black-screen one (a desktop): this doesn't apply.
    NotKiosk,
}

/// Where the portal asks a session's launcher to close its program: the
/// launcher's folder, and the old one while there is one.
fn close_request_paths(win_username: &str) -> Vec<std::path::PathBuf> {
    let name = format!("{}.req", win_username.to_lowercase());
    let mut paths = vec![shell_dir().join("close").join(&name)];
    if old_shell_dir().exists() {
        paths.push(old_shell_dir().join("close").join(name));
    }
    paths
}

/// Ask the launcher in this account's sessions to close its program safely (it
/// checks four times a second; sessions started by older versions check every
/// second). Doesn't wait. The request is a file only admins can
/// write; the launcher acts on each new one once.
pub fn request_close(win_username: &str) -> std::io::Result<()> {
    let at = format!("{:?}", std::time::SystemTime::now());
    for path in close_request_paths(win_username) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &at)?;
    }
    Ok(())
}

fn clear_close_request(win_username: &str) {
    for path in close_request_paths(win_username) {
        let _ = std::fs::remove_file(path);
    }
}

/// Session ids running the black-screen launcher: the launcher program (an
/// older copy renamed by an update too), or a session still running the
/// VBScript launcher of an earlier version, so a black-screen program is never
/// mistaken for a desktop (which would be signed out without the safe close).
pub fn kiosk_sessions_blocking() -> Vec<u32> {
    #[cfg(windows)]
    {
        let mut ids: Vec<u32> = crate::win::processes()
            .into_iter()
            .filter(|(pid, exe)| exe.to_lowercase().starts_with("access-portal-shell") || runs_script_launcher(*pid, exe))
            .filter_map(|(pid, _)| crate::win::session_of(pid))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
    #[cfg(not(windows))]
    Vec::new()
}

/// Whether this signed-in account is set up with a program of its own (rather
/// than a desktop). Unreadable settings count as yes.
pub fn has_program_blocking(win_username: &str) -> bool {
    #[cfg(windows)]
    {
        imp::has_program(win_username).unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        false
    }
}

/// This account's sessions that run the black-screen launcher.
fn kiosk_sessions_of(win_username: &str) -> (usize, Vec<u32>) {
    let mine: Vec<u32> = windows_sessions_blocking()
        .into_iter()
        .filter(|s| s.user.eq_ignore_ascii_case(win_username))
        .map(|s| s.id)
        .collect();
    let kiosk = kiosk_sessions_blocking();
    let both = mine.iter().copied().filter(|id| kiosk.contains(id)).collect();
    (mine.len(), both)
}

/// The launcher's log (it writes to %TEMP% of the account): the profile's
/// Temp folder, and each session's own Temp subfolder (Remote Desktop gives
/// every session one).
fn launcher_logs(win_username: &str, sessions: &[u32]) -> Vec<std::path::PathBuf> {
    #[cfg(windows)]
    {
        const LOG: &str = "access-portal-launcher.log";
        let Some(dir) = crate::win::user_info(win_username).ok().flatten().and_then(|u| crate::win::profile_path(&u.sid)) else {
            return Vec::new();
        };
        let temp = dir.join("AppData").join("Local").join("Temp");
        let mut logs = vec![temp.join(LOG)];
        logs.extend(sessions.iter().map(|id| temp.join(id.to_string()).join(LOG)));
        logs
    }
    #[cfg(not(windows))]
    {
        let _ = (win_username, sessions);
        Vec::new()
    }
}

/// What was added to a log since `from` (moved on to its end).
fn log_since(path: &std::path::Path, from: &mut u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else { return String::new() };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *from {
        *from = 0; // a new log
    }
    let mut text = Vec::new();
    if file.seek(SeekFrom::Start(*from)).is_err() || file.read_to_end(&mut text).is_err() {
        return String::new();
    }
    *from += text.len() as u64;
    String::from_utf8_lossy(&text).into_owned()
}

/// How long a program may take to exit once the closer has walked it through
/// its exit; still running after that, it is holding unsaved work.
const AFTER_CLOSER: std::time::Duration = std::time::Duration::from_millis(2500);
/// The same for Miracle, which can take several seconds to save and close its
/// company files after its last window goes. Answering "unsaved work" too early
/// would invite a forced sign-out while it is still writing.
const AFTER_CLOSER_MIRACLE: std::time::Duration = std::time::Duration::from_secs(15);

/// Whether the newest program a launcher log says it started runs with the
/// Miracle profile (`started … (pid N, profile miracle)`).
fn started_miracle(log: &std::path::Path) -> bool {
    std::fs::read_to_string(log)
        .ok()
        .and_then(|text| text.lines().rev().find(|l| l.contains("  started ")).map(|l| l.contains("profile miracle)")))
        .unwrap_or(false)
}

/// Close this account's black-screen program the way a person would, and wait
/// up to `timeout` for it to end. Never forces the program: one with unsaved
/// work stays open and the answer is `Busy`. Once it has closed, the
/// account's black-screen sessions are ended too (the launcher's own sign-out
/// doesn't always end a disconnected session). `app` names the program in the
/// progress steps.
pub async fn close_safely(win_username: &str, app: &str, timeout: std::time::Duration) -> SafeClose {
    use std::time::{Duration, Instant};
    let who = win_username.to_string();
    let Ok((sessions, kiosk, logs, unwatched)) = blocking(move || {
        let (sessions, kiosk) = kiosk_sessions_of(&who);
        let logs = launcher_logs(&who, &kiosk);
        let unwatched = sessions > 0 && kiosk.is_empty() && has_program_blocking(&who);
        (sessions, kiosk, logs, unwatched)
    })
    .await
    else {
        return SafeClose::Busy;
    };
    if sessions == 0 {
        return SafeClose::NoSession;
    }
    if unwatched {
        // Its launcher was stopped (by an antivirus, say): the program may still
        // be open, so this is not a desktop that can be signed out.
        tracing::warn!("{win_username} has a program but no launcher running; not signing it out");
        return SafeClose::Busy;
    }
    if kiosk.is_empty() {
        return SafeClose::NotKiosk;
    }
    // Where the logs end now, so only what the launcher writes after the
    // request is read.
    let grace = if logs.iter().any(|p| started_miracle(p)) { AFTER_CLOSER_MIRACLE } else { AFTER_CLOSER };
    let mut logs: Vec<(std::path::PathBuf, u64)> = logs
        .into_iter()
        .map(|p| {
            let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            (p, len)
        })
        .collect();
    crate::progress::step(format!("Asking {app} to close…"));
    if let Err(e) = request_close(win_username) {
        tracing::warn!("could not ask {win_username}'s program to close: {e}");
        return SafeClose::Busy;
    }
    let start = Instant::now();
    let mut closer_done: Option<Instant> = None;
    let mut program_closed = false;
    let mut shown = 0;
    let outcome = loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let who = win_username.to_string();
        let running = blocking(move || kiosk_sessions_of(&who).1).await.unwrap_or_else(|_| vec![0]);
        if running.is_empty() {
            break SafeClose::Closed;
        }
        for (path, from) in &mut logs {
            let text = log_since(path, from);
            if text.contains("program closed") {
                program_closed = true; // the launcher is on its way out
            }
            if closer_done.is_none() && (text.contains("app-close.ps1 finished") || text.contains("could not start app-close.ps1")) {
                closer_done = Some(Instant::now());
            }
        }
        if !program_closed && closer_done.is_some_and(|at| at.elapsed() >= grace) {
            break SafeClose::Busy;
        }
        if start.elapsed() >= timeout {
            break SafeClose::Busy;
        }
        let secs = start.elapsed().as_secs();
        if secs > shown {
            shown = secs;
            crate::progress::step(format!("Waiting for {app} to close ({secs} s)…"));
        }
    };
    clear_close_request(win_username);
    tracing::info!("safe close of {win_username}'s program: {outcome:?} after {} ms", start.elapsed().as_millis());
    if outcome == SafeClose::Closed {
        end_sessions(win_username, &kiosk).await;
    }
    outcome
}

/// After a safe close: give the account's black-screen sessions 2 s to end by
/// themselves (the launcher runs `shutdown /l`), then sign out any that are
/// left (their program has already closed, so nothing is lost) and wait for
/// that. On a test laptop `shutdown /l` never ended the session, so a longer
/// wait would only add to every sign-out.
async fn end_sessions(win_username: &str, ids: &[u32]) {
    use std::time::{Duration, Instant};
    let left = || {
        let (who, ids) = (win_username.to_string(), ids.to_vec());
        blocking(move || {
            windows_sessions_blocking()
                .into_iter()
                .filter(|s| s.user.eq_ignore_ascii_case(&who) && ids.contains(&s.id))
                .map(|s| s.id)
                .collect::<Vec<u32>>()
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut remaining = left().await.unwrap_or_default();
    while !remaining.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        remaining = left().await.unwrap_or_default();
    }
    if remaining.is_empty() {
        return;
    }
    crate::progress::step(format!("Signing {win_username} out of Windows…"));
    tracing::info!("{win_username}'s program closed but session(s) {remaining:?} stayed; signing them out");
    let ids = remaining.clone();
    let n = blocking(move || log_off_blocking(&ids)).await.unwrap_or(0);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut remaining = left().await.unwrap_or_default();
    while !remaining.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        remaining = left().await.unwrap_or_default();
    }
    if remaining.is_empty() {
        tracing::info!("signed {win_username} out of {n} session(s) after the safe close");
    } else {
        tracing::warn!("{win_username}'s session(s) {remaining:?} are still there after signing out");
    }
}

/// Give a Windows account exclusive access to one data folder: the account (and
/// administrators) may use it, and the folder stops inheriting the computer's
/// default "Users can read" access, so no other portal account can see inside.
/// The account keeps its normal read access to Windows and installed programs,
/// which is what lets the program run; it just cannot reach other data folders.
/// Idempotent, and additive across accounts (two accounts can share a folder).
pub async fn grant_folder(win_username: &str, dir: &str) -> anyhow::Result<()> {
    folder_acl(win_username, dir, "grant").await
}

/// Undo [`grant_folder`] for one account: remove its access to the folder. Other
/// accounts' access and the folder itself are left alone. Kept for when a folder
/// is unassigned; assignment today only grants.
#[allow(dead_code)]
pub async fn revoke_folder(win_username: &str, dir: &str) -> anyhow::Result<()> {
    folder_acl(win_username, dir, "revoke").await
}

#[cfg(windows)]
async fn folder_acl(win_username: &str, dir: &str, action: &str) -> anyhow::Result<()> {
    let (u, d, a) = (win_username.to_owned(), dir.to_owned(), action.to_owned());
    let full = blocking(move || folder_acl_blocking(&u, &d, &a)).await??;
    tracing::info!("folder access {action} for {win_username}: {dir}");
    // Repair anything an earlier version left without permissions: a walk of
    // every file, so it runs in the background, once per folder per run.
    static REPAIRED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    if action == "grant" && REPAIRED.lock().unwrap().insert(full.to_lowercase()) {
        tokio::task::spawn_blocking(move || repair_tree(&full));
    }
    Ok(())
}

#[cfg(not(windows))]
async fn folder_acl(win_username: &str, dir: &str, _action: &str) -> anyhow::Result<()> {
    let _ = (win_username, dir);
    Ok(())
}

/// The full path of a data folder the portal may change the permissions of.
/// Refuses drive roots and the Windows / program / profile folders so a
/// mistyped folder can never lock the operating system.
#[cfg(windows)]
fn checked_folder(dir: &str) -> anyhow::Result<String> {
    if dir.trim().is_empty() {
        bail!("No folder was given.");
    }
    let path = std::path::Path::new(dir);
    if !path.is_dir() {
        bail!("The folder '{dir}' does not exist on this computer.");
    }
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).display().to_string();
    let full = full.trim_end_matches('\\').to_string();
    let lower = full.to_lowercase();
    if full.chars().count() <= 3 {
        bail!("Refusing to change permissions on a drive root ({full}).");
    }
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let protected = [
        var("SystemRoot"),
        var("ProgramFiles"),
        var("ProgramFiles(x86)"),
        var("ProgramData"),
        var("SystemDrive").map(|d| format!("{}\\Users", d.trim_end_matches('\\'))),
    ];
    for p in protected.into_iter().flatten() {
        let p = p.trim_end_matches('\\').to_lowercase();
        if lower == p || p.starts_with(&format!("{lower}\\")) {
            bail!("Refusing to change permissions on a system folder ({full}).");
        }
    }
    Ok(full)
}

/// Grants or removes one account's exclusive access to one data folder with
/// `icacls`. Refuses drive roots and the Windows / program / profile regions so
/// a mistyped folder can never lock the operating system. Returns the folder's
/// full path.
#[cfg(windows)]
fn folder_acl_blocking(user: &str, dir: &str, action: &str) -> anyhow::Result<String> {
    let full = checked_folder(dir)?;
    match action {
        "grant" => {
            // Inheritable rights on the folder itself, then stop it inheriting
            // from its parent (the computer's default "Users" read). Everything
            // inside inherits from this folder, so it all follows. Only the top
            // folder is changed: doing this to every file (/T) leaves files with
            // no permissions at all.
            // The administrators group alone is not enough: an administrator's
            // everyday programs (Explorer, Miracle) run without the group's
            // rights unless started "as administrator", so each administrator
            // account is named too, or it is locked out of its own data.
            let account = format!("{user}:(OI)(CI)M");
            let admins: Vec<String> = admin_accounts().iter().map(|sid| format!("*{sid}:(OI)(CI)F")).collect();
            let mut args = vec![full.as_str(), "/grant", "*S-1-5-32-544:(OI)(CI)F", "*S-1-5-18:(OI)(CI)F"];
            args.extend(admins.iter().map(String::as_str));
            args.extend([account.as_str(), "/C", "/Q"]);
            let code = icacls(&args);
            if code != 0 {
                bail!("Could not grant {user} access to {full} (icacls {code}).");
            }
            let code = icacls(&[&full, "/inheritance:r", "/C", "/Q"]);
            if code != 0 {
                bail!("Could not lock {full} to its users (icacls {code}).");
            }
        }
        "revoke" => {
            icacls(&[&full, "/remove:g", user, "/C", "/Q"]);
        }
        other => bail!("Unknown action {other}."),
    }
    Ok(full)
}

/// The administrator accounts that keep full use of every locked data folder:
/// the members of BUILTIN\Administrators and the account the portal runs as.
#[cfg(windows)]
pub(crate) fn admin_accounts() -> Vec<String> {
    let mut sids: Vec<String> = match crate::win::administrators() {
        Ok(members) => members.into_iter().map(|(sid, _)| sid).collect(),
        Err(e) => {
            tracing::warn!("reading the administrators for folder access: {e:#}");
            Vec::new()
        }
    };
    sids.extend(crate::win::my_sid().ok());
    sids.retain(|s| s.starts_with("S-1-") && s != "S-1-5-18");
    sids.sort();
    sids.dedup();
    sids
}

/// Give every administrator account back full use of the data folders an
/// earlier version locked to the administrators group only (which locked the
/// administrator out of everyday use). Only folders that are locked and still
/// miss an administrator are changed, so this does nothing once they are fixed.
#[cfg(windows)]
pub fn keep_admin_folder_access(dirs: Vec<String>) {
    let admins = admin_accounts();
    if admins.is_empty() {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let Ok(full) = checked_folder(dir.trim()) else { continue };
        if !seen.insert(full.to_lowercase()) {
            continue;
        }
        let Some(access) = crate::win::folder_access(std::path::Path::new(&full)) else { continue };
        // Only folders that look locked by the portal: no inherited permissions,
        // and the administrators group and SYSTEM already in full control.
        let locked = access.protected
            && access.full.iter().any(|s| s == crate::win::ADMINISTRATORS_SID)
            && access.full.iter().any(|s| s == "S-1-5-18");
        if !locked {
            continue;
        }
        let missing: Vec<String> =
            admins.iter().filter(|sid| !access.full.contains(sid)).map(|sid| format!("*{sid}:(OI)(CI)F")).collect();
        if missing.is_empty() {
            continue;
        }
        let mut args = vec![full.as_str(), "/grant"];
        args.extend(missing.iter().map(String::as_str));
        args.extend(["/C", "/Q"]);
        match icacls(&args) {
            0 => tracing::info!("gave {} administrator account(s) back access to {full}", missing.len()),
            code => tracing::warn!("could not give the administrators back access to {full} (icacls {code})"),
        }
    }
}

#[cfg(not(windows))]
pub fn keep_admin_folder_access(_dirs: Vec<String>) {}

/// Run a Windows tool with no window; its exit code (-1 if it didn't start).
#[cfg(windows)]
fn run_tool(program: &str, args: &[&str]) -> i32 {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .status()
        .map(|s| s.code().unwrap_or(-1))
        .unwrap_or(-1)
}

#[cfg(windows)]
fn icacls(args: &[&str]) -> i32 {
    run_tool("icacls", args)
}

/// Give back normal (inherited) permissions to anything under `root` that has
/// none at all, as an earlier version could leave behind.
#[cfg(windows)]
fn repair_tree(root: &str) {
    let start = std::time::Instant::now();
    let (mut checked, mut fixed, mut failed) = (0usize, 0usize, 0usize);
    let mut stack = vec![std::path::PathBuf::from(root)];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            checked += 1;
            if crate::win::has_empty_dacl(&path) == Some(true) {
                let p = path.display().to_string();
                let mut ok = icacls(&[&p, "/reset", "/C", "/Q"]) == 0;
                if !ok {
                    run_tool("takeown", &["/F", &p, "/A"]);
                    ok = icacls(&[&p, "/reset", "/C", "/Q"]) == 0;
                }
                if ok {
                    fixed += 1;
                } else {
                    failed += 1;
                }
            }
            // Its own permissions are fixed first, so it can be listed now.
            if entry.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()) {
                stack.push(path);
            }
        }
    }
    tracing::info!(
        "checked {checked} item(s) in {root} for missing permissions in {} ms: {fixed} repaired, {failed} could not be",
        start.elapsed().as_millis()
    );
}

/// A Windows session on this computer.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub struct WinSession {
    pub id: u32,
    pub user: String,
    /// 0 active, 1 connected, 4 disconnected, ... (WTS_CONNECTSTATE_CLASS).
    pub state: u32,
    /// Seconds since the session was disconnected (0 if it isn't).
    pub disconnected_secs: u64,
    /// The account is a Windows administrator.
    pub admin: bool,
}

pub const WTS_ACTIVE: u32 = 0;
pub const WTS_DISCONNECTED: u32 = 4;

/// Every signed-in Windows session on this computer.
pub fn windows_sessions_blocking() -> Vec<WinSession> {
    #[cfg(windows)]
    {
        let admins: Vec<String> = match crate::win::administrators() {
            Ok(members) => members.into_iter().map(|(_, name)| name).collect(),
            Err(e) => {
                tracing::warn!("listing Windows sessions: {e:#}");
                Vec::new()
            }
        };
        crate::win::sessions()
            .into_iter()
            .map(|s| WinSession {
                admin: admins.iter().any(|a| a.eq_ignore_ascii_case(&s.user)),
                id: s.id,
                user: s.user,
                state: s.state,
                disconnected_secs: s.disconnected_secs,
            })
            .collect()
    }
    #[cfg(not(windows))]
    Vec::new()
}

/// Sign these Windows sessions out (their apps close); waits for each to end.
pub fn log_off_blocking(ids: &[u32]) -> usize {
    #[cfg(windows)]
    {
        ids.iter().filter(|&&id| crate::win::log_off(id, true)).count()
    }
    #[cfg(not(windows))]
    {
        let _ = ids;
        0
    }
}

/// Open Windows' own viewer on a user's session, on this computer's screen:
/// watch it, or (with `control`) use its keyboard and mouse too. With
/// `ask`, the user is asked first and can refuse.
pub fn shadow(session_id: u32, control: bool, ask: bool) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("mstsc.exe");
        command.arg(format!("/shadow:{session_id}"));
        if control {
            command.arg("/control");
        }
        if !ask {
            command.arg("/noConsentPrompt");
        }
        command.spawn().context("starting Remote Desktop Connection")?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (session_id, control, ask);
        bail!("Viewing a session needs Windows.")
    }
}

/// Windows' rule for viewing sessions: with the user's permission (1), or
/// without asking (2). Both allow control.
pub fn set_shadow_policy(ask: bool) {
    #[cfg(windows)]
    {
        let value = if ask { 1 } else { 2 };
        let key = r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services";
        let ok = crate::win::Key::create(crate::win::HKEY_LOCAL_MACHINE, key).and_then(|k| k.set_dword("Shadow", value));
        if let Err(e) = ok {
            tracing::warn!("could not set the screen-viewing policy (needs administrator rights): {e:#}");
        }
    }
    #[cfg(not(windows))]
    let _ = ask;
}

/// What this computer needs to serve portal sessions, checked (and with `fix`,
/// repaired) by `host_setup.ps1`: one JSON object per check.
pub fn setup_blocking(fix: &[String]) -> anyhow::Result<Vec<serde_json::Value>> {
    let action = if fix.is_empty() { "check" } else { "fix" };
    let result = run_setup_script(action, fix, '[').and_then(|v| match v {
        serde_json::Value::Array(list) => Ok(list),
        other => bail!("unexpected answer from the setup script: {other}"),
    });
    // Into portal.log too, so a problem report shows what happened.
    match &result {
        Ok(checks) => {
            for c in checks {
                let id = c["id"].as_str().unwrap_or("?");
                let detail = c["detail"].as_str().unwrap_or("");
                if let Some(error) = c.get("error").and_then(|e| e.as_str()) {
                    tracing::warn!("setup {action} {id}: failed: {error} (now: {detail})");
                } else if fix.iter().any(|f| f.trim_end_matches("-repair") == id) {
                    tracing::info!("setup {action} {id}: ok={} ({detail})", c["ok"]);
                } else if c["ok"] != serde_json::Value::Bool(true) {
                    tracing::info!("setup {action} {id}: not ok ({detail})");
                }
            }
        }
        Err(e) => tracing::warn!("setup {action} {}: {e:#}", fix.join(",")),
    }
    result
}

/// The port Remote Desktop listens on (3389 unless somebody changed it).
pub fn rdp_port() -> u16 {
    #[cfg(windows)]
    {
        use crate::win::{Key, HKEY_LOCAL_MACHINE};
        let key = Key::open(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp", false);
        if let Some(port) = key.ok().flatten().and_then(|k| k.get_dword("PortNumber")).and_then(|p| u16::try_from(p).ok()) {
            return port;
        }
    }
    3389
}

/// Whether a repair of RDP Wrapper is running, or was cut off half way (the
/// note `host_setup.ps1` keeps while it changes anything).
#[cfg(windows)]
pub fn repair_unfinished() -> bool {
    std::path::Path::new(r"C:\Program Files\RDP Wrapper\undo\state.json").exists()
}

/// What the automatic repair of `host_setup.ps1` did.
#[derive(serde::Deserialize)]
pub struct AutoRepair {
    /// `nothing`, `waiting`, `repaired` or `failed`.
    pub result: String,
    pub detail: String,
}

/// Repair Remote Desktop's settings if it listens to nobody. The script decides
/// whether it may (`Auto-Repair` in `host_setup.ps1`).
#[cfg(windows)]
pub fn auto_repair_blocking() -> anyhow::Result<AutoRepair> {
    let done: AutoRepair = serde_json::from_value(run_setup_script("auto", &[], '{')?).context("reading the repair's answer")?;
    tracing::info!("setup auto: {}: {}", done.result, done.detail);
    Ok(done)
}

/// Windows, Remote Desktop and antivirus facts for a problem report
/// (`host_setup.ps1` with `AP_ACTION=info`).
pub fn system_info_blocking() -> anyhow::Result<serde_json::Value> {
    run_setup_script("info", &[], '{')
}

/// Run `host_setup.ps1` and parse the last line of its output that starts with `open`.
fn run_setup_script(action: &str, fix: &[String], open: char) -> anyhow::Result<serde_json::Value> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::sync::atomic::{AtomicU32, Ordering};
        static RUN: AtomicU32 = AtomicU32::new(0);
        // Too long for -EncodedCommand (the command line limit), so run it as a file.
        let path = std::env::temp_dir().join(format!(
            "access-portal-setup-{}-{}.ps1",
            std::process::id(),
            RUN.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, include_str!("host_setup.ps1")).context("writing the setup script")?;
        let ini_urls = std::env::var("ACCESS_PORTAL_SERVICE_URL")
            .map(|base| format!("{}/v1/rdpwrap.ini", base.trim_end_matches('/')))
            .unwrap_or_default();
        let mut command = std::process::Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&path)
            .env("AP_ACTION", action)
            .env("AP_FIX", fix.join(","))
            .env("AP_INI_URLS", ini_urls)
            .creation_flags(0x0800_0000);
        // A repair may restart Remote Desktop a few times on a slow computer.
        let repairs = matches!(action, "fix" | "auto");
        let minutes = if repairs { 15 } else if action == "recover" { 8 } else { 3 };
        let out = output_within(command, std::time::Duration::from_secs(minutes * 60));
        let _ = std::fs::remove_file(&path);
        let out = out.context("starting PowerShell")?;
        let Some(out) = out else {
            let recover = || Ok(serde_json::from_value(run_setup_script("recover", &[], '{')?)?);
            bail!(after_stop(minutes, repairs && repair_unfinished(), recover))
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let last = stdout.lines().rev().find(|l| l.trim_start().starts_with(open)).unwrap_or("");
        serde_json::from_str(last.trim()).with_context(|| {
            format!("unexpected answer from the setup script: {}{}", stdout.trim(), String::from_utf8_lossy(&out.stderr).trim())
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (action, fix, open);
        bail!("Setting up the computer needs Windows.")
    }
}

/// What to say when the setup script took too long and was stopped. If that was in
/// the middle of a repair, the repair is first undone, once.
#[cfg(any(windows, test))]
fn after_stop(minutes: u64, unfinished: bool, recover: impl FnOnce() -> anyhow::Result<AutoRepair>) -> String {
    let next = if unfinished {
        recover().map_or_else(|e| format!("Undoing it failed: {e:#}"), |done| done.detail)
    } else {
        "Try again, or restart the computer first.".into()
    };
    format!("It took more than {minutes} minutes and was stopped. {next}")
}

/// Run a command to its end, or stop it and everything it started after `limit`
/// (`None`).
#[cfg(any(windows, test))]
fn output_within(mut command: std::process::Command, limit: std::time::Duration) -> std::io::Result<Option<std::process::Output>> {
    use std::io::Read;
    use std::process::Stdio;
    fn read(mut from: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = from.read_to_end(&mut all);
            let _ = send.send(all);
        });
        receive
    }
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (stdout, stderr) = (child.stdout.take().map(read), child.stderr.take().map(read));
    let end = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= end {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &child.id().to_string()])
                    .creation_flags(0x0800_0000)
                    .output();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // Not for ever: something it left running may still hold the pipe.
    let text = |r: Option<std::sync::mpsc::Receiver<Vec<u8>>>| r.and_then(|r| r.recv_timeout(std::time::Duration::from_secs(5)).ok()).unwrap_or_default();
    Ok(Some(std::process::Output { status, stdout: text(stdout), stderr: text(stderr) }))
}

/// Free space on the drive holding `path`, in bytes (`None` if unknown).
pub fn disk_free(path: &std::path::Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        extern "system" {
            fn GetDiskFreeSpaceExW(dir: *const u16, free_to_caller: *mut u64, total: *mut u64, free: *mut u64) -> i32;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        (ok != 0).then_some(avail)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod install_tests {
    use super::*;

    fn folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ap-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn old_copy(dir: &std::path::Path, at: u32, bytes: &[u8]) {
        std::fs::write(dir.join(LAUNCHER_EXE.replace(".exe", &format!(".old-{at}.exe"))), bytes).unwrap();
    }

    #[test]
    fn many_installs_at_once_leave_the_launcher_in_place() {
        let dir = folder("parallel");
        let exe = dir.join(LAUNCHER_EXE);
        for round in 0..100u32 {
            // Missing on even rounds, outdated on odd ones.
            if round % 2 == 0 {
                let _ = std::fs::remove_file(&exe);
            } else {
                std::fs::write(&exe, b"outdated").unwrap();
            }
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| {
                        start.wait();
                        install_into(&dir, b"current", |_| Ok(())).unwrap();
                    });
                }
            });
            assert_eq!(std::fs::read(&exe).unwrap(), b"current", "round {round}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_replacement_puts_the_old_launcher_back() {
        let dir = folder("undo");
        let exe = dir.join(LAUNCHER_EXE);
        std::fs::write(&exe, b"old").unwrap();
        let failed = replace_program(&exe, b"new", |from, to| {
            if from.extension().is_some_and(|e| e == "new") {
                return Err(std::io::Error::other("held by an antivirus"));
            }
            std::fs::rename(from, to)
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A launcher in use is replaced, and there is never a moment without one.
    #[cfg(windows)]
    #[test]
    fn a_running_launcher_is_replaced_without_a_gap() {
        let dir = folder("running");
        let exe = dir.join(LAUNCHER_EXE);
        let windows = std::env::var("SystemRoot").unwrap();
        std::fs::copy(format!(r"{windows}\System32\PING.EXE"), &exe).unwrap();
        let mut running = std::process::Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let done = std::sync::atomic::AtomicBool::new(false);
        let missing = std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let mut missing = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    missing += u32::from(!exe.exists());
                }
                missing
            });
            replace_program(&exe, b"new", |from, to| std::fs::rename(from, to)).unwrap();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            watch.join().unwrap()
        });
        assert_eq!(missing, 0);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        running.kill().unwrap();
        running.wait().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_start_after_a_stop_half_way_restores_the_launcher() {
        let dir = folder("halfway");
        let exe = dir.join(LAUNCHER_EXE);
        old_copy(&dir, 1, b"older");
        old_copy(&dir, 2, b"previous");
        // Even when the new one still can't be put there.
        let failed = replace_program(&exe, b"new", |from, to| {
            if from.extension().is_some_and(|e| e == "new") {
                return Err(std::io::Error::other("blocked"));
            }
            std::fs::rename(from, to)
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"previous");
        install_into(&dir, b"new", |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(all(test, windows))]
mod ready_tests {
    use super::*;
    use std::time::Instant;

    fn icacls(path: &std::path::Path, args: &[&str]) {
        assert!(std::process::Command::new("icacls").arg(path).args(args).output().unwrap().status.success());
    }

    #[test]
    fn a_launcher_that_cannot_start_is_installed_again_or_refused() {
        let dir = std::env::temp_dir().join(format!("ap-ready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let exe = dir.join(LAUNCHER_EXE);
        let installs = std::cell::Cell::new(0);
        let install = || {
            installs.set(installs.get() + 1);
            install_into(&dir, LAUNCHER, crate::win::protect)
        };
        let check = || ready_in(&dir, LAUNCHER, None, install);
        let timed = || {
            let start = Instant::now();
            check().unwrap();
            start.elapsed()
        };

        println!("missing, installed: {:?}", timed());
        assert_eq!(installs.get(), 1);
        println!("remembered: {:?}", timed());
        assert_eq!(installs.get(), 1);

        std::fs::write(&exe, b"not a program").unwrap();
        println!("replaced, installed again: {:?}", timed());
        assert_eq!(installs.get(), 2);

        std::fs::remove_file(&exe).unwrap();
        check().unwrap();
        assert_eq!(installs.get(), 3);

        icacls(&exe, &["/deny", "*S-1-5-32-545:(X)"]);
        check().unwrap();
        assert_eq!(installs.get(), 4);
        for path in [&dir, &exe, &dir.join("app-close.ps1"), &dir.join("close")] {
            assert_eq!(crate::win::access(path), Some(crate::win::Access { admins_only: true, users_run: true }), "{}", path.display());
        }

        // Somebody else may write, to the file or the folder, or owns it.
        for (path, args) in [
            (&exe, ["/grant", "*S-1-5-32-545:(M)"]),
            (&dir, ["/grant", "*S-1-1-0:(W)"]),
            (&exe, ["/setowner", "*S-1-5-32-545"]),
        ] {
            let before = installs.get();
            icacls(path, &args);
            assert!(!crate::win::access(path).unwrap().admins_only, "{args:?}");
            check().unwrap();
            assert_eq!(installs.get(), before + 1, "{args:?}");
            assert!(crate::win::access(path).unwrap().admins_only, "{args:?}");
        }
        // A deny that stops nothing is cleared too, not refused for ever.
        icacls(&dir, &["/deny", "*S-1-5-32-546:(W)"]);
        std::fs::write(&exe, b"not a program").unwrap();
        check().unwrap();

        let so_far = installs.get();
        std::thread::sleep(std::time::Duration::from_secs(31));
        println!("not remembered any more, unchanged: {:?}", timed());
        assert_eq!(installs.get(), so_far);

        // It stays broken: refused, after one try.
        std::fs::write(&exe, b"not a program").unwrap();
        assert!(ready_in(&dir, LAUNCHER, None, || Ok(())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hung_command_is_stopped() {
        let shell = |text: &str| {
            let (program, flag) = if cfg!(windows) { ("powershell.exe", "-Command") } else { ("sh", "-c") };
            let mut c = std::process::Command::new(program);
            c.args([flag, text]);
            c
        };
        let secs = std::time::Duration::from_secs;
        let out = output_within(shell("echo done"), secs(30)).unwrap().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
        let start = std::time::Instant::now();
        assert!(output_within(shell("sleep 60"), secs(1)).unwrap().is_none());
        assert!(start.elapsed() < secs(20));
    }

    #[test]
    fn a_stopped_repair_is_undone_once() {
        let done = || Ok(AutoRepair { result: "repaired".into(), detail: "It is tidied up.".into() });
        assert_eq!(after_stop(15, true, done), "It took more than 15 minutes and was stopped. It is tidied up.");
        assert_eq!(after_stop(15, true, || bail!("no answer")), "It took more than 15 minutes and was stopped. Undoing it failed: no answer");
        let text = after_stop(3, false, || panic!("nothing to undo"));
        assert_eq!(text, "It took more than 3 minutes and was stopped. Try again, or restart the computer first.");
    }

    #[test]
    fn reads_the_automatic_repairs_answer() {
        let done: AutoRepair = serde_json::from_str(r#"{"result":"waiting","detail":"A repair is already running."}"#).unwrap();
        assert_eq!((done.result.as_str(), done.detail.as_str()), ("waiting", "A repair is already running."));
    }

    /// host_setup.ps1 with stand-ins for the service, the downloads and the
    /// registry, in groups that run side by side.
    #[cfg(windows)]
    fn setup_script(group: &str) {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/src/host_setup.test.ps1");
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", file, group])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }

    #[cfg(windows)]
    #[test]
    fn setup_script_settings() {
        setup_script("settings");
    }

    #[cfg(windows)]
    #[test]
    fn setup_script_repair() {
        setup_script("repair");
    }

    #[cfg(windows)]
    #[test]
    fn setup_script_auto() {
        setup_script("auto");
    }
}

#[cfg(test)]
mod record_tests {
    use super::{every_account, may_record, shut_out};

    #[test]
    fn only_an_administrator_lifts_a_restriction() {
        assert!(!may_record(Some("app"), "full", "read"));
        assert!(may_record(Some("app"), "full", "full"));
        assert!(may_record(Some("unknown"), "full", "read"));
        assert!(may_record(Some("full"), "app", "read"));
        assert!(may_record(None, "full", "read"));
    }

    #[tokio::test]
    async fn the_record_is_complete_only_when_no_account_failed() {
        let names = || vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let mut seen = Vec::new();
        let complete = every_account(names(), |name| {
            seen.push(name.clone());
            async move {
                anyhow::ensure!(name != "b", "no such luck");
                Ok(())
            }
        })
        .await;
        assert!(!complete);
        assert_eq!(seen, names(), "the others are still handled");
        assert!(every_account(names(), |_| async { Ok(()) }).await);
    }

    #[test]
    fn who_counts_as_restricted() {
        // Recorded as restricted: whatever else says.
        assert!(shut_out(true, Some("app"), None));
        assert!(shut_out(true, Some("app"), Some(false)));
        // Recorded as not known, or signed in and restricted.
        assert!(shut_out(true, Some("unknown"), None));
        assert!(shut_out(true, Some("full"), Some(true)));
        assert!(shut_out(true, None, Some(true)));
        // A full desktop, and an account the portal never touched.
        assert!(!shut_out(true, Some("full"), None));
        assert!(!shut_out(true, None, None));
        // No complete record yet: an account it lacks cannot be told.
        assert!(shut_out(false, None, None));
        assert!(!shut_out(false, None, Some(false)));
    }
}

#[cfg(test)]
mod start_settings_tests {
    use super::*;

    #[test]
    fn rights_are_put_back_only_when_something_is_missing() {
        let sid = "S-1-5-21-1-2-3-1001";
        let fine = format!("D:AI(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;FA;;;{sid})");
        assert_eq!(repaired_rights(&fine, sid, "FA", false), None);
        // As `icacls /inheritance:r /grant Everyone:R /deny SYSTEM:F` leaves it.
        let broken = "D:PAI(D;;FA;;;SY)(D;;FA;;;BA)(A;;FR;;;WD)";
        assert_eq!(
            repaired_rights(broken, sid, "FA", false),
            Some(format!("D:PAI(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{sid})(A;;FR;;;WD)"))
        );
        // SYSTEM merely left out; an entry for children only does not count.
        let left_out = format!("D:P(A;OICIIO;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})");
        let repaired = repaired_rights(&left_out, sid, "FA", true).unwrap();
        assert!(repaired.contains("(A;OICI;FA;;;SY)"), "{repaired}");
        assert_eq!(repaired_rights(&repaired, sid, "FA", true), None);
        // A registry key.
        let key = format!("D:(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KA;;;{sid})(A;CI;KR;;;RC)");
        assert_eq!(repaired_rights(&key, sid, "KA", true), None);
    }

    #[test]
    fn only_the_accounts_own_sign_in_tasks_are_turned_off() {
        let names = [r"PC\anita".to_string(), "S-1-5-21-1-2-3-1001".to_string()];
        const PROGRAM: &str = "<Exec><Command>x.exe</Command></Exec>";
        let task = |who: &str, logon: &str, on: &str, action: &str| {
            format!(
                "<Task><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Principals><Principal id=\"Author\">\
                 <UserId>{who}</UserId><LogonType>{logon}</LogonType></Principal></Principals><Settings><Enabled>{on}</Enabled></Settings>\
                 <Actions Context=\"Author\">{action}</Actions></Task>"
            )
        };
        let found = |who: &str, logon: &str, on: &str, action: &str| sign_in_task(&task(who, logon, on, action), &names, |class| class == "{machine}");
        assert!(found(r"pc\Anita", "InteractiveToken", "true", PROGRAM));
        assert!(found("S-1-5-21-1-2-3-1001", "InteractiveToken", "true", PROGRAM));
        assert!(!found(r"PC\ravi", "InteractiveToken", "true", PROGRAM));
        assert!(!found(r"PC\anita", "Password", "true", PROGRAM));
        assert!(!found(r"PC\anita", "InteractiveToken", "false", PROGRAM));
        // A component: Windows' own are left, one the account registered is not.
        let component = |class: &str| format!("<ComHandler><ClassId>{class}</ClassId></ComHandler>");
        assert!(!found(r"PC\anita", "InteractiveToken", "true", &component("{machine}")));
        assert!(found(r"PC\anita", "InteractiveToken", "true", &component("{own}")));
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("<a>".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(utf16_text(&bytes), "<a>");
    }

    #[test]
    fn which_accounts_still_need_protecting() {
        // Restricted by an earlier version: its mark, or our launcher.
        assert!(restricted_unsealed(Some(1), true, false, true));
        assert!(restricted_unsealed(None, false, true, false));
        // The account removed both; the policies it cannot remove remain.
        assert!(restricted_unsealed(Some(1), false, false, true));
        // Done already.
        assert!(!restricted_unsealed(Some(SEAL), true, true, true));
        // A full desktop, or one somebody else gave a single policy.
        assert!(!restricted_unsealed(None, false, false, false));
        assert!(!restricted_unsealed(None, false, false, true));
        assert!(!restricted_unsealed(Some(1), false, false, false));
    }
}
