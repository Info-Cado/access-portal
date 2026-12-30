//! Changes to Windows accounts on the machine the portal runs on.
//!
//! A portal user's sessions run as a local Windows account. That account is in
//! one of two modes:
//!
//! - **app** (restricted): Run, the command prompt, PowerShell, Task Manager,
//!   the registry editor, Control Panel, drive C: and switching the computer
//!   off are blocked by per-account policies, and the portal offers the user
//!   only the apps assigned to them, never a desktop;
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

/// What [`prepare_sign_in`] did and met.
#[derive(Debug, Default)]
pub struct Prepared {
    /// Taken away or put right.
    pub done: Vec<String>,
    /// Could not be looked at. The account is connected all the same: the
    /// check after the sign-in still holds.
    pub problems: Vec<String>,
    /// A way out the account made that is still there: it is not connected.
    pub refused: Vec<String>,
    /// The account's settings restrict it, so a session without them is not
    /// what Windows should have made.
    pub restricted: bool,
}

/// Before the portal signs a restricted account in: put back the rights Windows
/// needs to load its profile, move an NTUSER.MAN aside, remove its sign-in
/// script and turn its scheduled tasks off.
pub async fn prepare_sign_in(win_username: &str) -> Prepared {
    #[cfg(windows)]
    {
        let _one_at_a_time = lock_account(win_username).await;
        let name = win_username.to_string();
        let started = std::time::Instant::now();
        let prepared = blocking(move || imp::prepare_sign_in(&name))
            .await
            .unwrap_or_else(|e| Prepared { problems: vec![format!("{e:#}")], ..Default::default() });
        tracing::debug!("prepared the sign-in of {win_username} in {} ms", started.elapsed().as_millis());
        prepared
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        Prepared::default()
    }
}

/// One connection's Windows sign-in, so that only a session Windows makes for
/// it can ever be ended.
pub struct SignIn {
    account: String,
    /// The account's sessions before this connection.
    before: Vec<u32>,
    since: i64,
}

impl SignIn {
    /// Note how things are, just before connecting. Until the settings are
    /// loaded (or the connection is over) the caller keeps what is returned
    /// with it, so that nothing else opens the account's settings file while
    /// Windows signs it in: that would give it a temporary profile.
    pub async fn begin(win_username: &str) -> (SignIn, tokio::sync::OwnedMutexGuard<()>) {
        let hold = lock_account(win_username).await;
        #[cfg(windows)]
        let (before, since) = {
            let name = win_username.to_string();
            let since = crate::win::now_filetime();
            // Not to be listed: then taken to have one, so none is ever ended.
            let before = blocking(move || sessions_of(&name)).await.map_or_else(|_| vec![0], |s| s.iter().map(|s| s.0).collect());
            (before, since)
        };
        #[cfg(not(windows))]
        let (before, since) = (Vec::new(), 0);
        (SignIn { account: win_username.to_string(), before, since }, hold)
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    /// Whether this connection can lead to a new Windows session at all: with
    /// one there already, it only comes back to it.
    pub fn can_start_a_session(&self) -> bool {
        self.before.is_empty()
    }

    /// The sessions Windows has made for this connection.
    pub async fn new_sessions(&self) -> Vec<u32> {
        #[cfg(windows)]
        {
            let (name, before, since) = (self.account.clone(), self.before.clone(), self.since);
            blocking(move || made_for(&before, since, &sessions_of(&name))).await.unwrap_or_default()
        }
        #[cfg(not(windows))]
        Vec::new()
    }

    /// Whether the account's settings are loaded.
    pub async fn settings_loaded(&self) -> bool {
        #[cfg(windows)]
        {
            let name = self.account.clone();
            blocking(move || imp::settings_loaded(&name)).await.unwrap_or(false)
        }
        #[cfg(not(windows))]
        true
    }
}

/// (Session, when it signed in) for each session of an account.
#[cfg(windows)]
fn sessions_of(win_username: &str) -> Vec<(u32, i64)> {
    let sessions = crate::win::sessions().into_iter();
    sessions.filter(|s| s.user.eq_ignore_ascii_case(win_username)).map(|s| (s.id, s.logon_time)).collect()
}

/// Of the sessions `now`, those made for a connection that began at `since`
/// with the sessions `before`: none when the account had one already, and never
/// one that signed in earlier, whatever was known about it then.
#[cfg_attr(not(windows), allow(dead_code))]
fn made_for(before: &[u32], since: i64, now: &[(u32, i64)]) -> Vec<u32> {
    if !before.is_empty() {
        return Vec::new();
    }
    now.iter().filter(|(_, signed_in)| *signed_in >= since).map(|(id, _)| *id).collect()
}

/// Whether the owner or the list of a file (SDDL) lets the account `sid`
/// write it: only then can it have made or changed what the file says.
#[cfg_attr(not(windows), allow(dead_code))]
fn account_could_write(sddl: &str, sid: &str) -> bool {
    let owner = sddl.strip_prefix("O:").and_then(|rest| rest.split(['(', ':']).next()).map(|o| o.trim_end_matches(['G', 'D']));
    // Write data, change the list, take ownership.
    owner == Some(sid) || aces(sddl).1.iter().any(|a| a.kind == "A" && a.who == sid && a.bits() & 0x000C_0002 != 0)
}

/// Ask once more, with nothing changing the account meanwhile, before its new
/// session is ended: an administrator may just be giving it a full desktop.
/// The answer "not restricted" comes with what keeps it so while it is ended.
pub async fn still_unrestricted(win_username: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let hold = lock_account(win_username).await;
    (signed_in_restricted(win_username).await == Some(false)).then_some(hold)
}

/// After the sign-in: whether Windows made a restricted session (`None`: not
/// signed in yet, or the account need not be restricted any more).
pub async fn signed_in_restricted(win_username: &str) -> Option<bool> {
    #[cfg(windows)]
    {
        let name = win_username.to_string();
        blocking(move || imp::signed_in_restricted(&name)).await.and_then(|r| r).unwrap_or_else(|e| {
            tracing::warn!("checking the session of {win_username}: {e:#}");
            None
        })
    }
    #[cfg(not(windows))]
    {
        let _ = win_username;
        None
    }
}

/// One entry of a permission list (SDDL).
#[cfg_attr(not(windows), allow(dead_code))]
struct Ace<'a> {
    kind: &'a str,
    flags: &'a str,
    rights: &'a str,
    who: &'a str,
    text: &'a str,
}

/// The entries of a permission list, and what stands before them.
#[cfg_attr(not(windows), allow(dead_code))]
fn aces(sddl: &str) -> (&str, Vec<Ace<'_>>) {
    let list = sddl.find("D:").unwrap_or(sddl.len());
    let start = sddl[list..].find('(').map_or(sddl.len(), |at| list + at);
    let (head, rest) = sddl.split_at(start);
    let aces = rest.split_inclusive(')').filter_map(|text| {
        let mut f = text.trim_matches(['(', ')']).split(';');
        let (kind, flags, rights) = (f.next()?, f.next()?, f.next()?);
        let who = f.nth(2)?;
        Some(Ace { kind, flags, rights, who, text })
    });
    (head, aces.collect())
}

/// SYSTEM, its group, and the groups that SYSTEM is part of.
#[cfg_attr(not(windows), allow(dead_code))]
const SYSTEM_IS: [&str; 4] = ["SY", "BA", "WD", "AU"];

#[cfg_attr(not(windows), allow(dead_code))]
impl Ace<'_> {
    fn bits(&self) -> u32 {
        if let Some(hex) = self.rights.strip_prefix("0x") {
            return u32::from_str_radix(hex, 16).unwrap_or(0);
        }
        self.rights.as_bytes().chunks(2).fold(0, |bits, right| {
            bits | match right {
                b"FA" | b"GA" => 0x001F_01FF,
                b"FR" | b"GR" => 0x0012_0089,
                b"FW" | b"GW" => 0x0012_0116,
                b"CC" => 0x1,
                b"DC" => 0x2,
                b"WD" => 0x0004_0000,
                b"WO" => 0x0008_0000,
                // Registry keys.
                b"KA" => 0x000F_003F,
                b"KR" => 0x0002_0019,
                b"KW" => 0x0002_0006,
                _ => 0,
            }
        })
    }

    fn here(&self) -> bool {
        !self.flags.contains("IO")
    }

    /// A refusal to read or write the data that hits one of `these`.
    fn refuses(&self, these: &[&str]) -> bool {
        self.kind.ends_with('D') && self.here() && these.contains(&self.who) && self.bits() & 0x3 != 0
    }

    fn gives(&self, who: &str) -> bool {
        matches!(self.kind, "A" | "XA") && self.here() && self.who == who && self.bits() & 0x3 == 0x3
    }
}

/// Everyone, signed-in users and the Users group: an account is one of each.
#[cfg_attr(not(windows), allow(dead_code))]
const EVERYONE: [&str; 3] = ["WD", "AU", "BU"];

/// Whether Windows cannot load a profile that needs an object with these
/// rights: SYSTEM, or the account `sid` itself, cannot read and write it. It
/// then gives the account a temporary profile.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn profile_is_shut_out(sddl: &str, sid: &str) -> bool {
    let (head, aces) = aces(sddl);
    // No list at all lets everyone in.
    if !head.contains("D:") || head.contains("NO_ACCESS_CONTROL") {
        return false;
    }
    let reaches = |these: &[&str]| aces.iter().any(|a| these.iter().any(|who| a.gives(who)));
    aces.iter().any(|a| a.refuses(&SYSTEM_IS) || a.refuses(&[sid, "WD", "AU", "BU"]))
        || !reaches(&SYSTEM_IS)
        || !(reaches(&[sid]) || reaches(&EVERYONE))
}

/// The permission list with SYSTEM, Administrators and the account let in
/// again. `None` when nothing keeps the profile from loading.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn repaired_rights(sddl: &str, sid: &str, container: bool) -> Option<String> {
    if !profile_is_shut_out(sddl, sid) {
        return None;
    }
    let (head, all) = aces(sddl);
    let kept: Vec<&Ace> = all.iter().filter(|a| !a.refuses(&SYSTEM_IS) && !a.refuses(&[sid, "BU"])).collect();
    let flags = if container { "OICI" } else { "" };
    let added: String = ["SY", "BA", sid]
        .into_iter()
        .filter(|who| !kept.iter().any(|a| a.gives(who)))
        .map(|who| format!("(A;{flags};FA;;;{who})"))
        .collect();
    // After the refusals that stay, which come first in a list.
    let refusals = kept.iter().take_while(|a| a.kind.ends_with('D')).count();
    let text = |part: &[&Ace]| part.iter().map(|a| a.text).collect::<String>();
    // The owner is not set here.
    let head = &head[head.find("D:").unwrap_or(0)..];
    Some(format!("{head}{}{added}{}", text(&kept[..refusals]), text(&kept[refusals..])))
}

/// Whether a scheduled task (its XML) is one that is on, runs as the account
/// (`them` knows its names) while it is signed in, and runs something the
/// account could have chosen. Windows makes tasks for each account too, which
/// start a component of the whole computer (`machine` knows those).
#[cfg_attr(not(windows), allow(dead_code))]
fn sign_in_task(xml: &str, them: impl Fn(&str) -> bool, machine: impl Fn(&str) -> bool) -> bool {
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
    let as_them = value(principals, "UserId").is_some_and(|id| them(&id));
    // InteractiveTokenOrPassword still runs in the account's own open session
    // when no password is stored; only Password and S4U need one on file.
    let stored_password = value(principals, "LogonType").is_some_and(|t| t == "Password" || t == "S4U");
    let off = part("Settings").and_then(|s| value(s, "Enabled")).is_some_and(|on| on == "false");
    let Some(actions) = part("Actions") else { return false };
    // No program in any form (an action may carry attributes: `<Exec id=..>`),
    // and every component one of the whole computer.
    let mut classes = actions.split("<ClassId>").skip(1).map(|rest| rest.split('<').next().unwrap_or("").trim()).peekable();
    let windows_own = !actions.contains("<Exec") && classes.peek().is_some() && classes.all(machine);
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
    /// `portal`: the program the portal has for this account, when one of its
    /// users signs in as it. Returns whether it moved, and a note for Activity.
    pub fn move_to_launcher(name: &str, portal: Option<Option<super::Launch>>) -> Result<(bool, Option<String>)> {
        let untouched = Ok((false, None));
        let Some(user) = win::user_info(name)? else { return untouched };
        // Other accounts' settings are never opened: loading them while their
        // owner signs in could give that sign-in a temporary profile.
        if portal.is_none() && !portal_sids()?.unwrap_or_default().contains(&user.sid) {
            return untouched;
        }
        if builtin(&user.sid) || !win::has_profile(&user.sid) {
            return untouched;
        }
        let dir = win::profile_path(&user.sid).ok_or_else(|| anyhow!("Could not open the settings of {name}."))?;
        let Some(hive) = Hive::open(&user.sid, &dir)? else {
            bail!("Could not open the settings of {name}.");
        };
        let root = hive.root();
        let mut moved = move_shell(root)?;
        let mut note = None;
        // Never an administrator, whatever its settings say.
        let sealed = !admin_sids()?.contains(&user.sid) && needs_seal(root)?;
        if sealed {
            note = seal(name, root, portal)?;
            moved = true;
        }
        if moved {
            record(&user.sid, "app")?;
        }
        Ok((moved, note))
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
    /// change them. Only the policy values say so: the account cannot set or
    /// remove those, and a full desktop has none.
    fn needs_seal(root: &Key) -> Result<bool> {
        let no_run = root.open_sub(EXPLORER, false)?.and_then(|k| k.get_dword("NoRun")) == Some(1);
        Ok(super::restricted_unsealed(seal_of(root)?, no_run))
    }

    /// Protect the settings of an account restricted by an earlier version.
    /// The program is the portal's (`portal`), never what the account's own
    /// settings name; only an account that no portal user signs in as keeps
    /// its own, and that is noted. Returns the note.
    fn seal(name: &str, root: &Key, portal: Option<Option<super::Launch>>) -> Result<Option<String>> {
        let own = program_of(root)?;
        let (program, note) = match portal {
            Some(launch) => {
                let program = check_launch("app", launch.as_ref().filter(|l| !l.program.trim().is_empty()))?;
                let set = program.as_ref().map_or("", |p| p.program.as_str());
                let differs = !own.eq_ignore_ascii_case(set);
                let note = differs.then(|| {
                    format!(
                        "The settings of {name} named {} as its program. It now opens {}, as set in the portal.",
                        if own.is_empty() { "nothing" } else { &own },
                        if set.is_empty() { "no program" } else { set },
                    )
                });
                (program, note)
            }
            None => {
                let value = |key: &str| Ok::<_, anyhow::Error>(root.open_sub(MARKER, false)?.and_then(|k| k.get_string(key)).unwrap_or_default());
                let program = (!own.is_empty())
                    .then(|| Ok::<_, anyhow::Error>(Program { program: own.clone(), args: value("Args")?, dir: value("WorkDir")?, profile: value("Profile")? }))
                    .transpose()?;
                let note = program.as_ref().map(|p| {
                    format!("No portal user signs in as {name}, so its program stays as its own settings name it: {}. Check it.", p.program)
                });
                (program, note)
            }
        };
        restrict(root, program.as_ref())?;
        Ok(note)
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
        let root = Key::backup(win::HKEY_USERS, &user.sid)?;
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
    /// Policies that keep the account from switching the computer off: they take
    /// Shut down, Restart and Sleep off the Ctrl+Alt+Del screen, and Lock with
    /// them (the lock screen has a power button of its own).
    const NO_POWER: [(&str, &str); 2] = [(EXPLORER, "NoClose"), (SYSTEM, "DisableLockWorkstation")];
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
            if matches!(action, "app" | "full") && signed_in_before {
                // Or the settings below may not open.
                repair_profile(&profile_dir, sid);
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

    /// The folders and files Windows needs to load a profile: without its
    /// rights on one of these, it gives the account a temporary profile.
    const PROFILE_NEEDS: [&str; 6] = [
        "AppData",
        r"AppData\Local",
        r"AppData\Local\Microsoft",
        r"AppData\Local\Microsoft\Windows",
        "NTUSER.DAT",
        r"AppData\Local\Microsoft\Windows\UsrClass.dat",
    ];
    /// Repaired with them: the folder itself, and the two files' journals.
    const ALSO_REPAIRED: [&str; 5] = [
        "",
        "ntuser.dat.LOG1",
        "ntuser.dat.LOG2",
        r"AppData\Local\Microsoft\Windows\UsrClass.dat.LOG1",
        r"AppData\Local\Microsoft\Windows\UsrClass.dat.LOG2",
    ];

    /// Put those rights back: only when an administrator saves the account.
    fn repair_profile(dir: &std::path::Path, sid: &str) {
        // Top down: each folder before what is in it.
        for relative in ALSO_REPAIRED[..1].iter().chain(&PROFILE_NEEDS).chain(&ALSO_REPAIRED[1..]) {
            match win::repair_access(dir, relative, sid) {
                Ok(win::Repair::Fine) => {}
                Ok(win::Repair::Done) => tracing::warn!("put back the rights Windows needs on {}", dir.join(relative).display()),
                Ok(win::Repair::Stuck(why)) => tracing::warn!("{why}"),
                Err(e) => tracing::warn!("{e:#}"),
            }
        }
    }

    /// What would make Windows give the account a temporary profile. Only reads.
    fn check_profile(name: &str, dir: &std::path::Path, sid: &str, out: &mut super::Prepared) {
        for relative in PROFILE_NEEDS {
            let path = dir.join(relative);
            match win::security_of(&path) {
                Ok(Some((rights, read_only))) if super::profile_is_shut_out(&rights, sid) || (read_only && relative == "NTUSER.DAT") => {
                    out.refused.push(format!(
                        "Windows can no longer use {}: the account changed its rights. To put them back, open {name} in the portal \
                         and switch Full desktop on and then off again.",
                        path.display()
                    ));
                }
                Ok(_) => {}
                Err(e) => out.problems.push(format!("{e:#}")),
            }
        }
    }

    /// See [`super::prepare_sign_in`].
    pub fn prepare_sign_in(name: &str) -> super::Prepared {
        let mut out = super::Prepared::default();
        if let Err(e) = prepare(name, &mut out) {
            out.problems.push(format!("{e:#}"));
        }
        out
    }

    fn prepare(name: &str, out: &mut super::Prepared) -> Result<()> {
        // Without administrator rights nothing was set up, and nothing can be.
        if !win::is_elevated() {
            return Ok(());
        }
        let Some(user) = win::user_info(name)? else { return Ok(()) };
        let sid = user.sid.as_str();
        if builtin(sid) || admin_sids()?.iter().any(|a| a == sid) {
            return Ok(());
        }
        let record = recorded(sid)?;
        // Loaded: the account has a session, which this connection comes back
        // to. Nothing is refused then; that would keep its open work from it.
        let session = loaded(sid);
        if record.as_deref() == Some("full") && live(sid).unwrap_or(None) != Some(true) {
            return Ok(());
        }
        // Never signed in: there is no profile to have left anything in.
        if !win::has_profile(sid) {
            return Ok(());
        }
        // So that the check after the sign-in is made even when this stops early.
        out.restricted = record.as_deref() == Some("app");
        let dir = win::profile_path(sid).ok_or_else(|| anyhow!("Could not open the settings of {name}."))?;
        if !session && record.as_deref() == Some("app") {
            check_profile(name, &dir, sid, out);
            if !out.refused.is_empty() {
                return Ok(());
            }
        }
        // The account's own settings say what it is, not the record alone.
        let mut closed = false;
        let hive = match Hive::open(sid, &dir).and_then(|h| h.ok_or_else(|| anyhow!("Could not open the settings of {name}."))) {
            Ok(hive) => match restricted_at_all(hive.root()) {
                Ok(false) => {
                    out.restricted = false;
                    return Ok(());
                }
                Ok(true) => Some(hive),
                Err(e) => {
                    out.problems.push(format!("{e:#}"));
                    Some(hive)
                }
            },
            Err(e) => {
                closed = e.downcast_ref::<win::Unreadable>().is_some();
                out.problems.push(format!("{e:#}"));
                None
            }
        };
        if hive.is_none() && record.as_deref() != Some("app") {
            return Ok(());
        }
        out.restricted = true;
        // Windows loads such settings or not, but the account means to keep
        // the portal or itself out of them: what is in them cannot be trusted.
        if let Some(hive) = &hive {
            match hive.root().rights() {
                Ok(rights) => closed = super::profile_is_shut_out(&rights, sid),
                Err(e) => out.problems.push(format!("{e:#}")),
            }
        }
        if closed {
            out.refused.push(format!(
                "The account changed the rights on its own settings, so {name} cannot be restricted safely. Give the person a new \
                 Windows account."
            ));
        }
        match win::move_aside(&dir, MANDATORY) {
            Ok(Some(to)) => out.done.push(format!("Moved {MANDATORY} (it would have replaced the account's settings) to {}", to.display())),
            Ok(None) => {}
            Err(e) if there(&dir.join(MANDATORY)) => out.refused.push(format!("{e:#}")),
            Err(e) => out.problems.push(format!("{e:#}")),
        }
        if let Some(hive) = hive {
            // Accounts restricted by a version before 0.2.25 don't have it yet.
            if let Err(e) = keep_power_on(hive.root()) {
                out.problems.push(format!("{e:#}"));
            }
            remove_sign_in_commands(hive.root(), out);
        }
        disable_sign_in_tasks(name, sid, out);
        if session {
            let kept = std::mem::take(&mut out.refused);
            out.problems.extend(kept);
        }
        Ok(())
    }

    fn there(path: &std::path::Path) -> bool {
        let _rights = win::BackupRestore::begin();
        std::fs::symlink_metadata(path).is_ok()
    }

    /// Take away what would start something beside the program at sign-in.
    fn remove_sign_in_commands(root: &Key, out: &mut super::Prepared) {
        for (key, value, what) in SIGN_IN_COMMANDS {
            // The account can take administrators off a key to keep it.
            let k = match root.open_as_backup(key) {
                Ok(Some(k)) => k,
                Ok(None) => continue,
                Err(e) => {
                    out.problems.push(format!("{e:#}"));
                    continue;
                }
            };
            if let Some(command) = k.get_string(value) {
                match k.delete_value(value) {
                    Ok(()) => out.done.push(format!("Removed {what} the account had set: {command}")),
                    Err(e) => out.refused.push(format!("{e:#}")),
                }
            }
        }
    }

    /// Turn off the account's own scheduled tasks: it can make one that starts
    /// when it signs in. Only tasks it could have made (the account may write
    /// the task's file) that run while it is signed in; others stay, whatever
    /// their rights.
    fn disable_sign_in_tasks(name: &str, sid: &str, out: &mut super::Prepared) {
        let windows = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        let files = windows.join(r"System32\Tasks");
        let them = |id: &str| id.eq_ignore_ascii_case(sid) || win::sid_of(id).is_some_and(|found| found == sid);
        let machine = |class: &str| {
            // The second place is for components of Windows' own packaged apps.
            [r"SOFTWARE\Classes\CLSID", r"SOFTWARE\Classes\PackagedCom\ClassIndex"].iter().any(|list| {
                matches!(Key::open(win::HKEY_LOCAL_MACHINE, &format!(r"{list}\{class}"), false), Ok(Some(_)))
            })
        };
        let started = std::time::Instant::now();
        let written = tasks_the_account_could_write(&files, sid, out);
        let fileless = tasks_without_a_file(&files, &written);
        let mut candidates = written;
        candidates.extend(fileless.iter().cloned());
        tracing::debug!("looked at the scheduled task files in {} ms", started.elapsed().as_millis());
        let (mut done, mut refused, mut problems, mut unopened) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let looked = crate::tasks::visit(&candidates, &mut unopened, |task| {
            let path = task.path.clone();
            let file = files.join(path.trim_start_matches('\\'));
            // A task that cannot be opened is read from its file.
            let opened = task.xml();
            let locked = opened.is_none();
            let xml = opened.unwrap_or_else(|| win::read_as_backup(&file));
            let refusal = || {
                format!(
                    "The scheduled task {path} of {name} could not be turned off or deleted. Delete it in Task Scheduler, or give the \
                     person a new Windows account."
                )
            };
            match xml {
                Ok(xml) if !super::sign_in_task(&xml, them, machine) => {}
                Ok(_) if task.turn_off() => done.push(format!("Turned off the account's scheduled task {path}")),
                // The account can give its task rights that forbid turning it
                // off; an administrator can still delete it.
                Ok(_) if task.delete() => done.push(format!("Deleted the account's scheduled task {path}, which could not be turned off")),
                Ok(_) => refused.push(refusal()),
                // Locked even to an administrator, and reading its file (with
                // backup rights, above) also failed, whether because it is
                // gone or because even that could not read it: only the
                // task's own security descriptor (not the registry entry's,
                // which is always SYSTEM's) can still show whether the
                // account made it.
                Err(e) if locked => match win::task_own_rights(&path) {
                    Some(sd) if super::account_could_write(&sd, sid) && task.delete() => {
                        done.push(format!("Deleted the account's scheduled task {path}, which could not be opened or read"));
                    }
                    Some(sd) if super::account_could_write(&sd, sid) => refused.push(refusal()),
                    _ => problems.push(format!("Could not read the scheduled task {path}: {e:#}")),
                },
                Err(e) => problems.push(format!("Could not read the scheduled task {path}: {e:#}")),
            }
        });
        if let Err(e) = looked {
            problems.push(format!("{e:#}"));
        }
        out.done.append(&mut done);
        out.refused.append(&mut refused);
        out.problems.append(&mut problems);
        out.problems.append(&mut unopened);
    }

    /// The tasks (`\Folder\Name`) whose file the account may write, also ones
    /// that keep administrators from reading them. Under `\Microsoft` a
    /// standard user can make none, so that is not looked at.
    fn tasks_the_account_could_write(files: &std::path::Path, sid: &str, out: &mut super::Prepared) -> Vec<String> {
        let _rights = win::BackupRestore::begin();
        let mut found = Vec::new();
        let mut folders = vec![files.to_path_buf()];
        while let Some(folder) = folders.pop() {
            let entries = || -> std::io::Result<Vec<(std::path::PathBuf, bool)>> {
                std::fs::read_dir(&folder)?.map(|e| e.and_then(|e| Ok((e.path(), e.file_type()?.is_dir())))).collect()
            };
            let entries = match entries() {
                Ok(entries) => entries,
                Err(e) => {
                    out.problems.push(format!("Could not look through the scheduled tasks in {}: {e}", folder.display()));
                    continue;
                }
            };
            for (path, is_folder) in entries {
                if is_folder {
                    if path != files.join("Microsoft") {
                        folders.push(path);
                    }
                    continue;
                }
                match win::security_of(&path) {
                    Ok(Some((rights, _))) if super::account_could_write(&rights, sid) => {
                        found.push(format!(r"\{}", path.strip_prefix(files).unwrap_or(&path).display()));
                    }
                    Ok(_) => {}
                    Err(e) => out.problems.push(format!("{e:#}")),
                }
            }
        }
        found
    }

    /// The tasks the registry still lists (`already` found by their file is
    /// skipped) whose file the account deleted after registering it: the
    /// scheduler keeps running them from its own copy regardless.
    /// `\Microsoft` is Windows' own and never looked at. The cache entry
    /// itself is always SYSTEM's, whoever the task runs as, so it says
    /// nothing about who could have made the task; `disable_sign_in_tasks`
    /// still only acts once the task's own Principal says it is the
    /// account's, the same as for one found by its file.
    fn tasks_without_a_file(files: &std::path::Path, already: &[String]) -> Vec<String> {
        const TREE: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Schedule\TaskCache\Tree";
        // Held once for the whole walk: a nested `Key::backup` then shares it
        // (by its own thread-local count) instead of toggling the privilege
        // on every one of the (possibly 500+) entries below.
        let _rights = win::BackupRestore::begin().ok();
        let Ok(Some(root)) = Key::backup(win::HKEY_LOCAL_MACHINE, TREE) else { return Vec::new() };
        let mut found = Vec::new();
        let mut folders = vec![(root, String::new())];
        while let Some((key, prefix)) = folders.pop() {
            for name in key.sub_key_names() {
                if prefix.is_empty() && name.eq_ignore_ascii_case("Microsoft") {
                    continue;
                }
                let Ok(Some(sub)) = key.open_read_only_or_backup(&name) else { continue };
                let path = format!("{prefix}\\{name}");
                let is_new = sub.get_string("Id").is_some()
                    && !already.iter().any(|f| f.eq_ignore_ascii_case(&path))
                    // An unreadable folder must not hide a candidate; the
                    // destructive check later is the one that stays cautious.
                    && !files.join(path.trim_start_matches('\\')).try_exists().unwrap_or(false);
                if is_new {
                    found.push(path.clone());
                }
                folders.push((sub, path));
            }
        }
        found
    }

    /// Restricted by this version or any older one: an account whose move to
    /// this version failed still has the old shell, and counts.
    fn restricted_at_all(root: &Key) -> Result<bool> {
        Ok(says_restricted(root)? || our_shell(&shell_of(root)?))
    }

    pub fn settings_loaded(name: &str) -> bool {
        matches!(win::user_info(name), Ok(Some(user)) if loaded(&user.sid))
    }

    /// Whether the session Windows has made for the account is a restricted
    /// one; `None` while its settings are not loaded. A temporary profile, or
    /// settings from an NTUSER.MAN, are not.
    pub fn signed_in_restricted(name: &str) -> Result<Option<bool>> {
        if !win::is_elevated() {
            return Ok(None);
        }
        let Some(user) = win::user_info(name)? else { return Ok(None) };
        let sid = user.sid.as_str();
        // Given a full desktop since the connection began.
        if recorded(sid)?.as_deref() == Some("full") {
            return Ok(None);
        }
        // Not loaded, or not to be read at this moment: asked again.
        let Ok(Some(root)) = Key::backup(win::HKEY_USERS, sid) else { return Ok(None) };
        restricted_at_all(&root).map(Some)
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
        match Key::backup(win::HKEY_USERS, sid)? {
            Some(root) => says_restricted(&root).map(Some),
            None => Ok(None),
        }
    }

    /// Whether the account's settings are loaded, readable or not.
    fn loaded(sid: &str) -> bool {
        !matches!(Key::open(win::HKEY_USERS, sid, false), Ok(None))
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

    /// The folders a program needs: the one it is in and the one it starts in.
    pub fn program_folders(launch: &Launch) -> Result<Vec<String>> {
        let program = resolve_launch(launch)?;
        let home = std::path::Path::new(&program.program).parent().map(|p| p.display().to_string()).unwrap_or_default();
        let mut folders = vec![home];
        let same = |a: &str, b: &str| a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'));
        if !same(&folders[0], &program.dir) {
            folders.push(program.dir);
        }
        folders.retain(|f| !f.is_empty());
        Ok(folders)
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

    fn keep_power_on(root: &Key) -> Result<()> {
        NO_POWER.iter().try_for_each(|(key, value)| root.create_sub(key)?.set_dword(value, 1))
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
        keep_power_on(root)?;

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
        for (path, values) in remove.into_iter().chain(NO_POWER.iter().map(|(key, value)| (*key, std::slice::from_ref(value)))) {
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

            let power = || NO_POWER.map(|(key, value)| root.open_sub(key, false).unwrap().and_then(|k| k.get_dword(value)));
            assert_eq!(power(), [Some(1); 2]);

            remove_shell(root).unwrap();
            unrestrict(root).unwrap();
            assert_eq!(power(), [None; 2]);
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
        fn an_account_of_an_earlier_version_is_protected_with_the_portals_program() {
            let account = Scratch::new("seal");
            let root = &account.1;
            let portal = |name: &str| {
                let windows = std::env::var("SystemRoot").unwrap();
                Some(Some(Launch { program: format!(r"{windows}\System32\{name}"), ..Default::default() }))
            };
            // Never restricted: left alone, whatever it writes itself.
            root.create_sub(MARKER).unwrap().set_dword("Restricted", 1).unwrap();
            root.create_sub(MARKER).unwrap().set_string("Program", "x.exe").unwrap();
            assert!(!needs_seal(root).unwrap());
            restrict(root, Some(&program("charmap.exe"))).unwrap();
            // As an earlier version left it.
            let earlier = |root: &Key| {
                root.create_sub(SYSTEM).unwrap().delete_value("Shell").unwrap();
                root.create_sub(SYSTEM).unwrap().set_dword(SEAL_VALUE, 1).unwrap();
                remove_protected(root).unwrap();
            };
            earlier(root);
            // The account had named another program, and removed its mark.
            root.create_sub(MARKER).unwrap().set_string("Program", "other.exe").unwrap();
            root.create_sub(MARKER).unwrap().delete_value("Restricted").unwrap();
            root.create_sub(WINLOGON).unwrap().set_string("Shell", "other.exe").unwrap();
            assert!(restricted_at_all(root).unwrap() && needs_seal(root).unwrap());
            let note = seal("anita", root, portal("charmap.exe")).unwrap().expect("the difference is noted");
            assert!(note.contains("other.exe") && note.contains("charmap.exe"), "{note}");
            let (shell, stored, value) = protected(&account);
            assert_eq!(shell, Some(launcher_shell()));
            assert_eq!(account.get(WINLOGON, "Shell"), Some(launcher_shell()));
            assert!(stored.unwrap().ends_with("charmap.exe"));
            assert_eq!(value, Some(SEAL));
            assert!(!needs_seal(root).unwrap());
            // The same program: nothing to note.
            earlier(root);
            assert_eq!(seal("anita", root, portal("charmap.exe")).unwrap(), None);

            // No portal user: its own, and noted.
            earlier(root);
            assert!(seal("anita", root, None).unwrap().is_some());
            assert!(protected(&account).1.unwrap().ends_with("charmap.exe"));

            // A locked desktop gets no launcher.
            apply(root, "full", None).unwrap();
            assert!(!needs_seal(root).unwrap() && !restricted_at_all(root).unwrap());
            apply(root, "app", None).unwrap();
            earlier(root);
            assert_eq!(seal("anita", root, Some(None)).unwrap(), None);
            assert_eq!(protected(&account), (None, None, Some(SEAL)));
            assert_eq!(account.get(WINLOGON, "Shell"), None);
        }

        #[test]
        fn an_account_still_restricted_the_old_way_counts_as_restricted() {
            let account = Scratch::new("oldway");
            let shell = |text: &str| account.1.create_sub(WINLOGON).unwrap().set_string("Shell", text).unwrap();
            assert!(!restricted_at_all(&account.1).unwrap());
            for old in [r#"wscript.exe "C:\ProgramData\access-portal\app-shell.vbs""#, &launcher_shell()] {
                shell(old);
                assert!(restricted_at_all(&account.1).unwrap(), "{old}");
            }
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

        /// Take SYSTEM and Administrators off, as an account can on its own files.
        fn shut_out(path: &std::path::Path) {
            let path = path.display();
            cmd(&format!(r#"icacls "{path}" /inheritance:r /grant:r *S-1-1-0:(R)"#));
            cmd(&format!(r#"icacls "{path}" /deny *S-1-5-18:(F) *S-1-5-32-544:(F)"#));
        }

        fn is_shut_out(path: &std::path::Path) -> bool {
            crate::host::profile_is_shut_out(&win::security_of(path).unwrap().unwrap().0, &win::my_sid().unwrap())
        }

        // With the privileges off, as the portal runs: a remote sign-in, in
        // which tests run, has them on and hides what depends on them.
        #[test]
        fn rights_taken_off_a_settings_file_are_put_back() {
            win::drop_backup_rights();
            let me = win::my_sid().unwrap();
            let dir = folder("rights");
            let file = dir.join("NTUSER.DAT");
            std::fs::write(&file, "settings").unwrap();
            assert_eq!(win::repair_access(&dir, "NTUSER.DAT", &me).unwrap(), win::Repair::Fine);
            assert_eq!(win::repair_access(&dir, "missing", &me).unwrap(), win::Repair::Fine);
            assert_eq!(win::security_of(&dir.join("missing")).unwrap(), None);

            cmd(&format!(r#"attrib +r "{}""#, file.display()));
            shut_out(&file);
            assert!(std::fs::read_to_string(&file).is_err());
            assert!(is_shut_out(&file));
            assert!(win::security_of(&file).unwrap().unwrap().1, "read-only");
            assert_eq!(win::repair_access(&dir, "NTUSER.DAT", &me).unwrap(), win::Repair::Done);
            assert!(!is_shut_out(&file) && !win::security_of(&file).unwrap().unwrap().1);
            assert_eq!(win::repair_access(&dir, "NTUSER.DAT", &me).unwrap(), win::Repair::Fine);
            cmd(&format!(r#"icacls "{}" /reset"#, file.display()));
            std::fs::remove_dir_all(dir).unwrap();
        }

        /// A standard account can make a junction to a folder it may only read
        /// (tried on Windows 11; a hard link to such a file was refused, but
        /// other versions allow it). The rights must not follow either.
        #[test]
        fn a_repair_follows_no_link_out_of_the_profile() {
            win::drop_backup_rights();
            let dir = folder("links");
            let (profile, outside) = (dir.join("profile"), dir.join("outside"));
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::create_dir_all(outside.join("Local")).unwrap();
            let file = outside.join("theirs.dat");
            std::fs::write(&file, "theirs").unwrap();
            cmd(&format!(r#"mklink /H "{}" "{}""#, profile.join("NTUSER.DAT").display(), file.display()));
            cmd(&format!(r#"mklink /J "{}" "{}""#, profile.join("AppData").display(), outside.display()));
            shut_out(&file);
            shut_out(&outside.join("Local"));
            for name in ["NTUSER.DAT", r"AppData\Local"] {
                let me = win::my_sid().unwrap();
                let before = win::security_of(&profile.join(name)).unwrap();
                assert!(matches!(win::repair_access(&profile, name, &me).unwrap(), win::Repair::Stuck(_)), "{name}");
                assert_eq!(win::security_of(&profile.join(name)).unwrap(), before, "{name}");
            }
            assert!(is_shut_out(&file) && is_shut_out(&outside.join("Local")));
            cmd(&format!(r#"rmdir "{}""#, profile.join("AppData").display()));
            cmd(&format!(r#"icacls "{}" /reset & icacls "{}" /reset"#, file.display(), outside.join("Local").display()));
            std::fs::remove_dir_all(dir).unwrap();
        }

        /// The inner of two must not take the rights from the outer: a settings
        /// file could then not be unloaded again.
        #[test]
        fn backup_rights_stay_until_the_last_holder_lets_go() {
            use std::os::windows::fs::OpenOptionsExt;
            win::drop_backup_rights();
            let dir = folder("nest");
            let file = dir.join("closed");
            std::fs::write(&file, "x").unwrap();
            cmd(&format!(r#"icacls "{}" /inheritance:r /deny *S-1-1-0:(R)"#, file.display()));
            let reads = || std::fs::OpenOptions::new().read(true).custom_flags(0x0200_0000).open(&file).is_ok();
            assert!(!reads());
            let outer = win::BackupRestore::begin().unwrap();
            drop(win::BackupRestore::begin().unwrap());
            assert!(reads(), "the outer one still holds");
            drop(outer);
            assert!(!reads());
            cmd(&format!(r#"icacls "{}" /reset"#, file.display()));
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn sign_in_commands_are_removed_and_nothing_else() {
            let account = Scratch::new("script");
            let environment = account.1.create_sub("Environment").unwrap();
            environment.set_string("UserInitMprLogonScript", "explorer.exe").unwrap();
            environment.set_string("Path", r"C:\Tools").unwrap();
            account.1.create_sub(r"Software\Microsoft\Command Processor").unwrap().set_string("AutoRun", "explorer.exe").unwrap();
            // The account keeps administrators out of the key, to keep the script.
            let script = format!(
                "$k=[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('{}\\Environment','ReadWriteSubTree','ChangePermissions,ReadPermissions');\
                 $a=$k.GetAccessControl('Access');\
                 $a.AddAccessRule((New-Object Security.AccessControl.RegistryAccessRule((New-Object Security.Principal.SecurityIdentifier('S-1-5-32-544')),'SetValue,QueryValues','Deny')));\
                 $k.SetAccessControl($a)",
                account.0
            );
            assert!(std::process::Command::new("powershell.exe").args(["-NoProfile", "-Command", &script]).status().unwrap().success());
            win::drop_backup_rights();
            let mut out = crate::host::Prepared::default();
            remove_sign_in_commands(&account.1, &mut out);
            assert_eq!((out.done.len(), out.refused.len(), out.problems.len()), (2, 0, 0), "{out:?}");
            let now = account.1.open_as_backup("Environment").unwrap().unwrap();
            assert_eq!(now.get_string("UserInitMprLogonScript"), None);
            assert_eq!(now.get_string("Path").as_deref(), Some(r"C:\Tools"));
            let mut out = crate::host::Prepared::default();
            remove_sign_in_commands(&account.1, &mut out);
            assert!(out.done.is_empty());
        }

        #[test]
        fn settings_that_keep_administrators_out_are_still_read_and_changed() {
            let dir = folder("closed");
            let windows = std::env::var("SystemDrive").unwrap();
            std::fs::copy(format!(r"{windows}\Users\Default\NTUSER.DAT"), dir.join("NTUSER.DAT")).unwrap();
            let sid = format!("S-closed-{}", std::process::id());
            let name = format!("apt_{}", std::process::id());
            cmd(&format!(r#"reg load HKU\{name} "{}""#, dir.join("NTUSER.DAT").display()));
            let script = format!(
                "$k=[Microsoft.Win32.Registry]::Users.OpenSubKey('{name}','ReadWriteSubTree','ChangePermissions,ReadPermissions');\
                 $a=$k.GetAccessControl('Access');\
                 $a.AddAccessRule((New-Object Security.AccessControl.RegistryAccessRule((New-Object Security.Principal.SecurityIdentifier('S-1-5-32-544')),'FullControl','ContainerInherit','None','Deny')));\
                 $k.SetAccessControl($a); $k.Close()"
            );
            assert!(std::process::Command::new("powershell.exe").args(["-NoProfile", "-Command", &script]).status().unwrap().success());
            cmd(&format!(r"reg unload HKU\{name}"));
            win::drop_backup_rights();
            {
                let hive = Hive::open(&sid, &dir).unwrap().expect("loads");
                let key = hive.root().create_sub(r"Software\AccessPortalTest").unwrap();
                key.set_string("value", "x").unwrap();
                let read = hive.root().open_sub(r"Software\AccessPortalTest", false).unwrap().unwrap();
                assert_eq!(read.get_string("value").as_deref(), Some("x"));
                assert!(crate::host::profile_is_shut_out(&hive.root().rights().unwrap(), "S-1-5-21-1-2-3-1001"));
            }
            std::fs::remove_dir_all(dir).unwrap();
        }

        /// Run by the test below, in a process that it kills.
        #[test]
        #[ignore]
        fn hold_a_settings_file() {
            let Ok(dir) = std::env::var("AP_HOLD") else { return };
            let sid = std::env::var("AP_HOLD_SID").unwrap();
            let _hive = Hive::open(&sid, std::path::Path::new(&dir)).unwrap().expect("loads");
            std::thread::sleep(std::time::Duration::from_secs(60));
        }

        #[test]
        fn a_settings_file_is_not_left_loaded_when_the_portal_is_killed() {
            let dir = folder("killed");
            let windows = std::env::var("SystemDrive").unwrap();
            std::fs::copy(format!(r"{windows}\Users\Default\NTUSER.DAT"), dir.join("NTUSER.DAT")).unwrap();
            let sid = format!("S-test-{}", std::process::id());
            let loaded = || {
                let names = std::process::Command::new("reg").args(["query", "HKU"]).output().unwrap().stdout;
                String::from_utf8_lossy(&names).lines().any(|line| line.contains(r"\ap_") && line.ends_with(&sid))
            };
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "hold_a_settings_file"])
                .env("AP_HOLD", &dir)
                .env("AP_HOLD_SID", &sid)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let wait = |wanted: bool| (0..100).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                loaded() == wanted
            });
            assert!(wait(true), "the child did not load it");
            // Time for the guard to be waiting.
            std::thread::sleep(std::time::Duration::from_secs(3));
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(wait(false), "still loaded");
            let _ = std::fs::remove_dir_all(dir);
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
/// - encode Windows' H.264 in software: on the graphics card, every connection left
///   about 149 MB in the Remote Desktop service, and pictures came more slowly;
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
            (r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services", "AVCHardwareEncodePreferred", 0u32),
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
        cleanup_stale_image_quality();
    }
}

#[cfg(windows)]
const TS_POLICIES_KEY: &str = r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services";
#[cfg(windows)]
const PORTAL_STATE_KEY: &str = r"SOFTWARE\Access Portal";
#[cfg(windows)]
const IMAGE_QUALITY_VALUE: &str = "ImageQuality";
#[cfg(windows)]
const IMAGE_QUALITY_MANAGED: &str = "ImageQualityManaged";

/// Decision for the machine-wide `ImageQuality` RemoteFX Adaptive Graphics policy.
///
/// Rule: never overwrite a value set by an administrator or Group Policy, and
/// only delete `ImageQuality` if Access Portal itself created it (tracked by
/// `HKLM\SOFTWARE\Access Portal\ImageQualityManaged = 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageQualityAction {
    /// Leave the registry untouched.
    Keep,
    /// Write `ImageQualityManaged = 1` first, then `ImageQuality = 1`.
    SetLosslessAndMark,
    /// Remove `ImageQuality` and clear `ImageQualityManaged`.
    DeleteLosslessAndUnmark,
    /// Leave `ImageQuality` untouched, but remove a stale `ImageQualityManaged` marker.
    ClearMarkerOnly,
}

fn decide_image_quality(
    want_lossless: bool,
    current: Option<u32>,
    managed_by_portal: bool,
) -> ImageQualityAction {
    if want_lossless {
        match current {
            None => ImageQualityAction::SetLosslessAndMark,
            Some(1) => ImageQualityAction::Keep,
            Some(_) => {
                if managed_by_portal {
                    ImageQualityAction::ClearMarkerOnly
                } else {
                    ImageQualityAction::Keep
                }
            }
        }
    } else if managed_by_portal && current == Some(1) {
        ImageQualityAction::DeleteLosslessAndUnmark
    } else if managed_by_portal {
        ImageQualityAction::ClearMarkerOnly
    } else {
        ImageQualityAction::Keep
    }
}

/// Storage backend for `ImageQuality` + `ImageQualityManaged` so the per-connection
/// gate and crash recovery can be exhaustively unit-tested without touching HKLM.
pub trait ImageQualityStore: Send + Sync {
    /// Return `(current_image_quality, managed_by_portal)`.
    fn read(&self) -> (Option<u32>, bool);
    /// Record `ImageQualityManaged = 1` first, and only if that succeeds write
    /// `ImageQuality = 1`. Returns `Ok(())` when `ImageQuality = 1` is in place.
    fn write_managed_lossless(&self) -> Result<()>;
    /// Delete `ImageQuality` and clear `ImageQualityManaged`.
    fn delete_managed_lossless(&self) -> Result<()>;
    /// Clear a stale `ImageQualityManaged` marker without touching `ImageQuality`.
    fn clear_marker_only(&self);
}

/// Production registry backend on Windows (no-op on non-Windows).
#[derive(Default)]
pub struct SystemImageQualityStore;

impl ImageQualityStore for SystemImageQualityStore {
    fn read(&self) -> (Option<u32>, bool) {
        #[cfg(windows)]
        {
            use crate::win::{Key, HKEY_LOCAL_MACHINE};
            let current = Key::open(HKEY_LOCAL_MACHINE, TS_POLICIES_KEY, false)
                .ok()
                .flatten()
                .and_then(|k| k.get_dword(IMAGE_QUALITY_VALUE));
            let managed = Key::open(HKEY_LOCAL_MACHINE, PORTAL_STATE_KEY, false)
                .ok()
                .flatten()
                .and_then(|k| k.get_dword(IMAGE_QUALITY_MANAGED))
                == Some(1);
            (current, managed)
        }
        #[cfg(not(windows))]
        {
            (None, false)
        }
    }

    fn write_managed_lossless(&self) -> Result<()> {
        #[cfg(windows)]
        {
            use crate::win::{Key, HKEY_LOCAL_MACHINE};
            // Write ownership marker FIRST so a crash can never leave an untracked value.
            Key::create(HKEY_LOCAL_MACHINE, PORTAL_STATE_KEY)
                .and_then(|k| k.set_dword(IMAGE_QUALITY_MANAGED, 1))
                .context("recording ImageQualityManaged marker")?;
            if let Err(e) = Key::create(HKEY_LOCAL_MACHINE, TS_POLICIES_KEY)
                .and_then(|k| k.set_dword(IMAGE_QUALITY_VALUE, 1))
            {
                if let Ok(Some(k)) = Key::open(HKEY_LOCAL_MACHINE, PORTAL_STATE_KEY, true) {
                    let _ = k.delete_value(IMAGE_QUALITY_MANAGED);
                }
                return Err(e).context("setting ImageQuality = 1");
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            bail!("ImageQuality registry policy is only available on Windows")
        }
    }

    fn delete_managed_lossless(&self) -> Result<()> {
        #[cfg(windows)]
        {
            use crate::win::{Key, HKEY_LOCAL_MACHINE};
            if let Some(k) = Key::open(HKEY_LOCAL_MACHINE, TS_POLICIES_KEY, true)? {
                k.delete_value(IMAGE_QUALITY_VALUE)?;
            }
            if let Ok(Some(k)) = Key::open(HKEY_LOCAL_MACHINE, PORTAL_STATE_KEY, true) {
                let _ = k.delete_value(IMAGE_QUALITY_MANAGED);
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Ok(())
        }
    }

    fn clear_marker_only(&self) {
        #[cfg(windows)]
        {
            use crate::win::{Key, HKEY_LOCAL_MACHINE};
            if let Ok(Some(k)) = Key::open(HKEY_LOCAL_MACHINE, PORTAL_STATE_KEY, true) {
                let _ = k.delete_value(IMAGE_QUALITY_MANAGED);
            }
        }
    }
}

/// Crash recovery at portal start: remove any leftover portal-managed
/// `ImageQuality = 1` from an earlier process that exited while an exact
/// connection was starting. Never modifies an administrator's own value.
fn cleanup_stale_image_quality_with(store: &dyn ImageQualityStore) {
    let (current, managed) = store.read();
    match decide_image_quality(false, current, managed) {
        ImageQualityAction::DeleteLosslessAndUnmark => {
            if let Err(e) = store.delete_managed_lossless() {
                tracing::warn!("startup cleanup: could not remove leftover ImageQuality=1: {e:#}");
            } else {
                tracing::info!("startup cleanup: removed leftover portal-managed ImageQuality=1");
            }
        }
        ImageQualityAction::ClearMarkerOnly => {
            store.clear_marker_only();
            if let Some(other) = current.filter(|&v| v != 1) {
                tracing::info!(
                    "keeping existing administrator ImageQuality={other}; exact starts will fall back"
                );
            }
        }
        ImageQualityAction::Keep | ImageQualityAction::SetLosslessAndMark => {}
    }
}

#[cfg(windows)]
fn cleanup_stale_image_quality() {
    cleanup_stale_image_quality_with(&SystemImageQualityStore);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateMode {
    None,
    Exact,
    H264,
}

struct GateState<S> {
    mode: GateMode,
    /// Strict turn handoff: when an active wave finishes while the opposite
    /// mode is waiting, `prefer` pins the next wave to that waiting mode so
    /// newly arriving or earlier-waking tasks of the old mode cannot cut ahead.
    prefer: GateMode,
    active: usize,
    waiting_exact: usize,
    waiting_h264: usize,
    /// True when this gate wrote `ImageQuality = 1` for the current Exact wave
    /// and must delete it once `active` drops back to 0.
    wrote_lossless: bool,
    exact_enabled: bool,
    store: S,
}

/// Per-connection startup gate coordinating Windows' machine-wide `ImageQuality`
/// value between exact (Planar) connections and Full-desktop H.264 connections.
///
/// - Exact starts may share the gate concurrently; the first writes
///   `ImageQualityManaged = 1` then `ImageQuality = 1`, and the last deletes it
///   as soon as graphics capabilities are confirmed, the start fails, or the
///   bounded hold times out.
/// - H.264 starts wait until `ImageQuality` is gone, then share the H.264 phase
///   until Windows confirms H.264 capabilities (or timeout/failure).
/// - Fair turn-taking prevents either mode from starving the other.
/// - An administrator's own `ImageQuality` value is never overwritten or deleted.
pub struct ImageQualityGate<S: ImageQualityStore = SystemImageQualityStore> {
    state: std::sync::Mutex<GateState<S>>,
    notify: tokio::sync::Notify,
    max_wait_us: std::sync::atomic::AtomicU64,
}

/// Active hold on [`ImageQualityGate`]; releases automatically on drop so errors,
/// cancellations, or timeouts never leak `ImageQuality = 1`.
pub struct GateGuard<S: ImageQualityStore = SystemImageQualityStore> {
    gate: std::sync::Arc<ImageQualityGate<S>>,
    mode: GateMode,
    /// True when `ImageQuality = 1` is active for this exact connection.
    pub exact_enabled: bool,
    /// How long this connection waited to enter the gate.
    pub waited: std::time::Duration,
    acquired_at: std::time::Instant,
    released: bool,
}

pub type ImageQualityGuard = GateGuard<SystemImageQualityStore>;

impl<S: ImageQualityStore> GateGuard<S> {
    /// How long this guard has held the gate since acquisition.
    pub fn hold_elapsed(&self) -> std::time::Duration {
        self.acquired_at.elapsed()
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut st = self.gate.state.lock().unwrap();
        st.active = st.active.saturating_sub(1);
        if st.active == 0 {
            if self.mode == GateMode::Exact && st.wrote_lossless {
                if let Err(e) = st.store.delete_managed_lossless() {
                    tracing::warn!("could not remove portal-managed ImageQuality=1 after exact start: {e:#}");
                }
                st.wrote_lossless = false;
            }
            st.exact_enabled = false;
            st.prefer = match self.mode {
                GateMode::Exact if st.waiting_h264 > 0 => GateMode::H264,
                GateMode::H264 if st.waiting_exact > 0 => GateMode::Exact,
                _ => GateMode::None,
            };
            st.mode = GateMode::None;
            drop(st);
            self.gate.notify.notify_waiters();
        }
    }
}

impl<S: ImageQualityStore> Drop for GateGuard<S> {
    fn drop(&mut self) {
        self.release_inner();
    }
}

impl<S: ImageQualityStore> ImageQualityGate<S> {
    pub fn new(store: S) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(GateState {
                mode: GateMode::None,
                prefer: GateMode::None,
                active: 0,
                waiting_exact: 0,
                waiting_h264: 0,
                wrote_lossless: false,
                exact_enabled: false,
                store,
            }),
            notify: tokio::sync::Notify::new(),
            max_wait_us: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn record_wait(&self, waited: std::time::Duration) {
        let us = waited.as_micros().min(u64::MAX as u128) as u64;
        self.max_wait_us.fetch_max(us, std::sync::atomic::Ordering::Relaxed);
    }

    /// Maximum wait observed across all connections since portal start (milliseconds).
    pub fn max_wait_ms(&self) -> f64 {
        self.max_wait_us.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.0
    }

    /// Enter the startup gate for an exact (Planar) connection, waiting up to `timeout`.
    pub async fn enter_exact(
        self: &std::sync::Arc<Self>,
        timeout: std::time::Duration,
    ) -> Option<GateGuard<S>> {
        let start = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + timeout;
        {
            let mut st = self.state.lock().unwrap();
            st.waiting_exact += 1;
        }
        let entered = loop {
            let notified = self.notify.notified();
            {
                let mut st = self.state.lock().unwrap();
                let can_enter = (st.mode == GateMode::None
                    && (st.waiting_h264 == 0 || st.prefer == GateMode::Exact))
                    || (st.mode == GateMode::Exact && st.waiting_h264 == 0);
                if can_enter {
                    st.waiting_exact -= 1;
                    if st.prefer == GateMode::Exact {
                        st.prefer = GateMode::None;
                    }
                    if st.active == 0 {
                        let (current, managed) = st.store.read();
                        match decide_image_quality(true, current, managed) {
                            ImageQualityAction::SetLosslessAndMark => {
                                match st.store.write_managed_lossless() {
                                    Ok(()) => {
                                        st.wrote_lossless = true;
                                        st.exact_enabled = true;
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "exact start: could not set ImageQuality=1 (needs administrator rights): {e:#}"
                                        );
                                        st.wrote_lossless = false;
                                        st.exact_enabled = false;
                                    }
                                }
                            }
                            ImageQualityAction::Keep => {
                                // Already 1 (admin-set or leftover) -> exact works; never delete admin's value.
                                // Admin set another value (0/2/3/4) -> never overwrite; exact_enabled=false.
                                st.wrote_lossless = managed && current == Some(1);
                                st.exact_enabled = current == Some(1);
                                if let Some(other) = current.filter(|&v| v != 1) {
                                    tracing::info!(
                                        "keeping existing administrator ImageQuality={other}; exact start falling back"
                                    );
                                }
                            }
                            ImageQualityAction::ClearMarkerOnly => {
                                st.store.clear_marker_only();
                                st.wrote_lossless = false;
                                st.exact_enabled = false;
                                if let Some(other) = current.filter(|&v| v != 1) {
                                    tracing::info!(
                                        "keeping existing administrator ImageQuality={other}; exact start falling back"
                                    );
                                }
                            }
                            ImageQualityAction::DeleteLosslessAndUnmark => {
                                st.wrote_lossless = false;
                                st.exact_enabled = false;
                            }
                        }
                    }
                    let exact_enabled = st.exact_enabled;
                    st.mode = GateMode::Exact;
                    st.active += 1;
                    break Some(exact_enabled);
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let mut st = self.state.lock().unwrap();
                st.waiting_exact = st.waiting_exact.saturating_sub(1);
                if st.waiting_exact == 0 && st.prefer == GateMode::Exact {
                    st.prefer = GateMode::None;
                }
                drop(st);
                self.notify.notify_waiters();
                break None;
            }
        };
        let waited = start.elapsed();
        self.record_wait(waited);
        entered.map(|exact_enabled| GateGuard {
            gate: std::sync::Arc::clone(self),
            mode: GateMode::Exact,
            exact_enabled,
            waited,
            acquired_at: std::time::Instant::now(),
            released: false,
        })
    }

    /// Enter the startup gate for a Full-desktop H.264 connection, waiting up to
    /// `timeout` for any in-progress exact starts to finish and remove `ImageQuality = 1`.
    pub async fn enter_h264(
        self: &std::sync::Arc<Self>,
        timeout: std::time::Duration,
    ) -> Option<GateGuard<S>> {
        let start = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + timeout;
        {
            let mut st = self.state.lock().unwrap();
            st.waiting_h264 += 1;
        }
        let entered = loop {
            let notified = self.notify.notified();
            {
                let mut st = self.state.lock().unwrap();
                let can_enter = (st.mode == GateMode::None
                    && (st.waiting_exact == 0 || st.prefer == GateMode::H264))
                    || (st.mode == GateMode::H264 && st.waiting_exact == 0);
                if can_enter {
                    st.waiting_h264 -= 1;
                    if st.prefer == GateMode::H264 {
                        st.prefer = GateMode::None;
                    }
                    if st.active == 0 {
                        // Safety belt: if a stale portal-managed value somehow lingered, clear it.
                        let (current, managed) = st.store.read();
                        if managed && current == Some(1) {
                            let _ = st.store.delete_managed_lossless();
                        }
                    }
                    st.mode = GateMode::H264;
                    st.active += 1;
                    break true;
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let mut st = self.state.lock().unwrap();
                st.waiting_h264 = st.waiting_h264.saturating_sub(1);
                if st.waiting_h264 == 0 && st.prefer == GateMode::H264 {
                    st.prefer = GateMode::None;
                }
                drop(st);
                self.notify.notify_waiters();
                break false;
            }
        };
        let waited = start.elapsed();
        self.record_wait(waited);
        if entered {
            Some(GateGuard {
                gate: std::sync::Arc::clone(self),
                mode: GateMode::H264,
                exact_enabled: false,
                waited,
                acquired_at: std::time::Instant::now(),
                released: false,
            })
        } else {
            None
        }
    }
}

/// Process-wide per-connection `ImageQuality` mode gate.
pub fn image_quality_gate() -> &'static std::sync::Arc<ImageQualityGate<SystemImageQualityStore>> {
    static GATE: std::sync::LazyLock<std::sync::Arc<ImageQualityGate<SystemImageQualityStore>>> =
        std::sync::LazyLock::new(|| ImageQualityGate::new(SystemImageQualityStore));
    &GATE
}

/// True when the local Windows host can use per-connection lossless graphics
/// (`ImageQuality = 1` managed by the portal, or already set to `1` by admin).
pub fn egfx_lossless_policy_enabled() -> bool {
    #[cfg(windows)]
    {
        let (current, _) = SystemImageQualityStore.read();
        current.is_none() || current == Some(1)
    }
    #[cfg(not(windows))]
    {
        false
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

/// For sessions that must not be used: nobody looks at them from this moment,
/// and then they are signed out, which takes Windows a while for a new
/// desktop. Returns how many were signed out.
pub fn end_at_once_blocking(sessions: &[u32]) -> usize {
    #[cfg(windows)]
    {
        sessions.iter().for_each(|&id| crate::win::disconnect(id));
        sessions.iter().filter(|&&id| crate::win::log_off(id, true)).count()
    }
    #[cfg(not(windows))]
    {
        let _ = sessions;
        0
    }
}

/// Unload settings files an earlier run of the portal left loaded (it was
/// stopped half way): their accounts would get a temporary profile.
pub async fn unload_left_over_settings() {
    #[cfg(windows)]
    if crate::win::is_elevated() {
        match blocking(crate::win::unload_left_over_hives).await {
            Ok(0) => {}
            Ok(n) => tracing::warn!("closed {n} settings file(s) an earlier run had left open"),
            Err(e) => tracing::warn!("closing settings files left open: {e:#}"),
        }
    }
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
/// portal's value among the policies ([`SEAL`] once done; earlier versions set
/// another together with `no_run`). Full desktop removes both.
#[cfg_attr(not(windows), allow(dead_code))]
fn restricted_unsealed(seal: Option<u32>, no_run: bool) -> bool {
    seal.is_some_and(|seal| seal != SEAL) && no_run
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
pub async fn update_launcher(portal_accounts: Vec<(String, Option<Launch>)>) -> Vec<(String, String)> {
    let (mut notes, mut failed) = (Vec::new(), false);
    #[cfg(windows)]
    {
        if !(old_shell_dir().exists() || shell_dir().exists()) || !crate::win::is_elevated() {
            return notes;
        }
        if let Err(e) = blocking(install_launcher_files).await.and_then(|r| r) {
            tracing::warn!("updating the launcher: {e:#}");
            return notes;
        }
        // Once they have all moved, their settings are not opened again, unless
        // an older version has been here since (it writes its script anew).
        let moved = shell_dir().join(MOVED);
        let written = |path: std::path::PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let script = written(old_shell_dir().join(SCRIPT_LAUNCHER));
        if written(moved.clone()).is_some_and(|at| script.is_none_or(|s| s < at)) {
            return notes;
        }
        let names = match blocking(crate::win::user_names).await.and_then(|r| r) {
            Ok(names) => names,
            Err(e) => {
                tracing::warn!("moving accounts to the new launcher: {e:#}");
                return notes;
            }
        };
        for name in names {
            let _one_at_a_time = lock_account(&name).await;
            let who = name.clone();
            let used = portal_accounts.iter().find(|(a, _)| a.eq_ignore_ascii_case(&name)).map(|(_, launch)| launch.clone());
            match blocking(move || imp::move_to_launcher(&who, used)).await.and_then(|r| r) {
                Ok((moved, note)) => {
                    if moved {
                        tracing::info!("moved {name} to the new launcher");
                    }
                    notes.extend(note.map(|note| (name, note)));
                }
                Err(e) => {
                    tracing::warn!("protecting the restriction of {name}: {e:#}");
                    failed = true;
                    let detail = format!("Could not protect the restriction of {name}; it works as before. {e:#}");
                    notes.push((name, detail));
                }
            }
        }
        // A failed account is tried again at the next start.
        if !failed {
            if let Err(e) = std::fs::write(&moved, "") {
                tracing::warn!("noting that the accounts have moved: {e}");
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (portal_accounts, &mut notes, &mut failed);
    notes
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
    let _one_at_a_time = FOLDER_CHANGES.lock().unwrap_or_else(|e| e.into_inner());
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

/// icacls reads a folder's permissions, changes them and writes them back: two
/// at once on one folder would lose one of the changes.
#[cfg(windows)]
static FOLDER_CHANGES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Let each account use the folder its program is in, where it can't. That
/// happens when the program's own folder was chosen as somebody's data folder:
/// [`grant_folder`] closes it to everyone else, and their program does not
/// start. A company folder inside that is closed by itself stays closed.
pub async fn open_program_folders(accounts: Vec<(String, Launch)>) {
    #[cfg(windows)]
    if let Err(e) = blocking(move || {
        for (user, launch) in accounts {
            match open_program_folder(&user, &launch) {
                Ok(opened) => opened.iter().for_each(|dir| tracing::info!("gave {user} its program's folder {dir}")),
                Err(e) => tracing::warn!("checking the program's folder for {user}: {e:#}"),
            }
        }
    })
    .await
    {
        tracing::warn!("checking the programs' folders: {e:#}");
    }
    #[cfg(not(windows))]
    let _ = accounts;
}

/// [`open_program_folders`] for one account; the folders it was given.
#[cfg(windows)]
fn open_program_folder(user: &str, launch: &Launch) -> anyhow::Result<Vec<String>> {
    const READ_AND_RUN: u32 = 0x12_00A9;
    let Some(account) = crate::win::user_info(user)? else { return Ok(Vec::new()) };
    let inside = |dir: &str, var: &str| {
        let parent = std::env::var(var).unwrap_or_default().trim_end_matches('\\').to_lowercase();
        !parent.is_empty() && dir.to_lowercase().starts_with(&format!("{parent}\\"))
    };
    let mut opened = Vec::new();
    for dir in imp::program_folders(launch)? {
        let path = std::path::Path::new(&dir);
        let _one_at_a_time = FOLDER_CHANGES.lock().unwrap_or_else(|e| e.into_inner());
        let rights = crate::win::effective_rights(&account.sid, &crate::win::owner_sid(path)?, &crate::win::dacl_sddl(path)?)?;
        if rights & READ_AND_RUN == READ_AND_RUN {
            continue;
        }
        let full = checked_folder(&dir)?;
        if inside(&full, "SystemRoot") || full.to_lowercase().starts_with(&users_folder()) {
            bail!("{full} is closed to it, and not a folder the portal may open.");
        }
        // What Windows gives everyone there: only reading in Program Files, and
        // elsewhere writing too (Miracle does not start without it).
        let may = if inside(&full, "ProgramFiles") || inside(&full, "ProgramFiles(x86)") { "RX" } else { "M" };
        let code = icacls(&[&full, "/grant", &format!("*{}:(OI)(CI){may}", account.sid), "/C", "/Q"]);
        if code != 0 {
            bail!("Could not grant access to {full} (icacls {code}).");
        }
        opened.push(full);
    }
    Ok(opened)
}

/// Where the Windows profiles are, in lower case, with a backslash at the end.
#[cfg(windows)]
fn users_folder() -> String {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    format!("{}\\users\\", drive.trim_end_matches('\\').to_lowercase())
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
        let _one_at_a_time = FOLDER_CHANGES.lock().unwrap_or_else(|e| e.into_inner());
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
mod program_folder_tests {
    use super::*;

    /// Two temporary Windows accounts, so it needs an administrator:
    /// cargo test --lib program_folder -- --ignored
    #[test]
    #[ignore]
    fn a_program_folder_closed_for_one_account_opens_for_the_next() {
        struct Clean(Vec<String>, std::path::PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                self.0.iter().for_each(|n| drop(crate::win::delete_user(n)));
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
        let id = std::process::id();
        let drive = std::env::var("SystemDrive").unwrap();
        let root = std::path::PathBuf::from(format!(r"{drive}\ap-program-folder-{id}"));
        let names = [format!("ap_pf_a{id}"), format!("ap_pf_b{id}")];
        let _clean = Clean(names.to_vec(), root.clone());
        let sids = names.each_ref().map(|name| {
            crate::win::add_user(name, &format!("Aa1!{}", crate::auth::random_windows_password()), "temporary test").unwrap();
            crate::win::add_to_group(&crate::win::name_of_sid("S-1-5-32-545").unwrap(), name).unwrap();
            crate::win::user_info(name).unwrap().unwrap().sid
        });
        let (home, company) = (root.join("MIRACLE9070"), root.join("MIRACLE9070").join("CMP-A"));
        std::fs::create_dir_all(&company).unwrap();
        let exe = home.join("miracle.exe");
        std::fs::copy(format!(r"{}\System32\hostname.exe", std::env::var("SystemRoot").unwrap()), &exe).unwrap();
        let launch = Launch { program: exe.display().to_string(), ..Default::default() };
        let rights = |who: usize, path: &std::path::Path| {
            let owner = crate::win::owner_sid(path).unwrap();
            crate::win::effective_rights(&sids[who], &owner, &crate::win::dacl_sddl(path).unwrap()).unwrap()
        };
        const MODIFY: u32 = 0x13_01BF;
        let list = || crate::win::dacl_sddl(&home).unwrap();

        // As Windows makes it, there is nothing to do.
        let before = list();
        assert!(open_program_folder(&names[1], &launch).unwrap().is_empty());
        assert_eq!(list(), before);

        // The company folder is the first account's; so is, by mistake, the program's.
        folder_acl_blocking(&names[0], &company.display().to_string(), "grant").unwrap();
        folder_acl_blocking(&names[0], &format!(r"{}\", home.display()), "grant").unwrap();
        assert_eq!((rights(1, &home), rights(1, &exe)), (0, 0));

        assert_eq!(open_program_folder(&names[1], &launch).unwrap().len(), 1);
        assert_eq!((rights(1, &home) & MODIFY, rights(1, &exe) & MODIFY), (MODIFY, MODIFY));
        assert_eq!(rights(0, &home) & MODIFY, MODIFY);
        assert_eq!(rights(1, &company), 0, "the other account's company folder was opened");
        let after = list();
        assert!(open_program_folder(&names[1], &launch).unwrap().is_empty());
        assert_eq!(list(), after);
    }

    #[test]
    fn a_program_and_its_start_folder_are_named_once() {
        let windows = std::env::var("SystemRoot").unwrap();
        let launch = Launch { program: format!(r"{windows}\System32\charmap.exe"), ..Default::default() };
        assert_eq!(imp::program_folders(&launch).unwrap(), [format!(r"{windows}\System32")]);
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

    #[test]
    fn image_quality_policy_never_overwrites_admin_and_cleans_only_own_value() {
        use super::{decide_image_quality, ImageQualityAction as A};
        // Default (want lossless):
        // - Absent -> set 1 and mark as portal-managed.
        assert_eq!(decide_image_quality(true, None, false), A::SetLosslessAndMark);
        assert_eq!(decide_image_quality(true, None, true), A::SetLosslessAndMark);
        // - Already 1 -> keep as is (do not mark an admin-set 1 as portal-managed).
        assert_eq!(decide_image_quality(true, Some(1), false), A::Keep);
        assert_eq!(decide_image_quality(true, Some(1), true), A::Keep);
        // - Admin/GPO set another value (2=High, 3=Medium, 4=Default) -> NEVER overwrite.
        assert_eq!(decide_image_quality(true, Some(3), false), A::Keep);
        assert_eq!(decide_image_quality(true, Some(2), true), A::ClearMarkerOnly);

        // Switched off (EGFX_LOSSLESS=off):
        // - Portal set it (managed + still 1) -> remove it and clear marker.
        assert_eq!(decide_image_quality(false, Some(1), true), A::DeleteLosslessAndUnmark);
        // - Admin set 1 (not managed) -> NEVER delete admin's value.
        assert_eq!(decide_image_quality(false, Some(1), false), A::Keep);
        // - Admin changed value to 3 after portal set 1 -> leave value, clear marker.
        assert_eq!(decide_image_quality(false, Some(3), true), A::ClearMarkerOnly);
        // - Already absent -> clear stale marker if present, else no-op.
        assert_eq!(decide_image_quality(false, None, true), A::ClearMarkerOnly);
        assert_eq!(decide_image_quality(false, None, false), A::Keep);
    }

    struct MemStore {
        inner: std::sync::Arc<std::sync::Mutex<MemStoreState>>,
    }

    #[derive(Default)]
    struct MemStoreState {
        iq: Option<u32>,
        managed: bool,
        writes: usize,
        deletes: usize,
        marker_before_value: bool,
    }

    impl MemStore {
        fn new(iq: Option<u32>, managed: bool) -> (Self, std::sync::Arc<std::sync::Mutex<MemStoreState>>) {
            let inner = std::sync::Arc::new(std::sync::Mutex::new(MemStoreState {
                iq,
                managed,
                writes: 0,
                deletes: 0,
                marker_before_value: false,
            }));
            (Self { inner: std::sync::Arc::clone(&inner) }, inner)
        }
    }

    impl super::ImageQualityStore for MemStore {
        fn read(&self) -> (Option<u32>, bool) {
            let st = self.inner.lock().unwrap();
            (st.iq, st.managed)
        }

        fn write_managed_lossless(&self) -> anyhow::Result<()> {
            let mut st = self.inner.lock().unwrap();
            // Verify marker is recorded first, then ImageQuality=1.
            st.managed = true;
            st.marker_before_value = st.managed && st.iq.is_none();
            st.iq = Some(1);
            st.writes += 1;
            Ok(())
        }

        fn delete_managed_lossless(&self) -> anyhow::Result<()> {
            let mut st = self.inner.lock().unwrap();
            if st.iq.take().is_some() {
                st.deletes += 1;
            }
            st.managed = false;
            Ok(())
        }

        fn clear_marker_only(&self) {
            self.inner.lock().unwrap().managed = false;
        }
    }

    #[test]
    fn portal_killed_while_value_is_set_recovers_on_next_start() {
        let (store, st) = MemStore::new(Some(1), true);
        super::cleanup_stale_image_quality_with(&store);
        let s = st.lock().unwrap();
        assert_eq!(s.iq, None);
        assert!(!s.managed);
        assert_eq!(s.deletes, 1);

        // An admin's own ImageQuality=1 (without portal marker) is NEVER deleted.
        let (admin_store, admin_st) = MemStore::new(Some(1), false);
        super::cleanup_stale_image_quality_with(&admin_store);
        let a = admin_st.lock().unwrap();
        assert_eq!(a.iq, Some(1));
        assert!(!a.managed);
        assert_eq!(a.deletes, 0);
    }

    #[tokio::test]
    async fn exact_start_that_hangs_releases_value_on_timeout_and_unblocks_h264() {
        use std::time::Duration;
        let (store, st) = MemStore::new(None, false);
        let gate = super::ImageQualityGate::new(store);

        let g_exact = gate.enter_exact(Duration::from_secs(1)).await.unwrap();
        assert!(g_exact.exact_enabled);
        {
            let s = st.lock().unwrap();
            assert_eq!(s.iq, Some(1));
            assert!(s.managed);
            assert!(s.marker_before_value);
        }

        // H.264 tries to enter while exact start hangs past a short wait timeout.
        assert!(gate.enter_h264(Duration::from_millis(40)).await.is_none());

        // Exact start hold times out and drops its guard -> value deleted immediately.
        drop(g_exact);
        {
            let s = st.lock().unwrap();
            assert_eq!(s.iq, None);
            assert!(!s.managed);
            assert_eq!(s.deletes, 1);
        }

        // H.264 can now enter cleanly with ImageQuality absent.
        let g_h264 = gate.enter_h264(Duration::from_secs(1)).await.unwrap();
        assert_eq!(st.lock().unwrap().iq, None);
        drop(g_h264);
    }

    #[tokio::test]
    async fn h264_start_waits_until_exact_finishes_and_value_is_gone() {
        use std::time::Duration;
        let (store, st) = MemStore::new(None, false);
        let gate = super::ImageQualityGate::new(store);

        let g1 = gate.enter_exact(Duration::from_secs(1)).await.unwrap();
        let g2 = gate.enter_exact(Duration::from_secs(1)).await.unwrap();
        assert_eq!(st.lock().unwrap().writes, 1, "concurrent exact starts share one write");

        let gate_h = std::sync::Arc::clone(&gate);
        let st_h = std::sync::Arc::clone(&st);
        let h_task = tokio::spawn(async move {
            let g_h = gate_h.enter_h264(Duration::from_secs(2)).await.unwrap();
            let seen_iq = st_h.lock().unwrap().iq;
            let waited = g_h.waited;
            drop(g_h);
            (seen_iq, waited)
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!h_task.is_finished(), "H.264 must wait while exact starts hold gate");

        // Releasing first exact keeps ImageQuality=1 while second exact is still starting.
        drop(g1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(st.lock().unwrap().iq, Some(1));
        assert!(!h_task.is_finished());

        // Releasing last exact removes ImageQuality=1 and wakes H.264.
        drop(g2);
        let (seen_iq, waited) = h_task.await.unwrap();
        assert_eq!(seen_iq, None, "H.264 must see ImageQuality absent");
        assert!(waited >= Duration::from_millis(40));
        assert!(gate.max_wait_ms() >= 40.0);
    }

    #[tokio::test]
    async fn admin_own_value_is_never_overwritten_or_deleted() {
        use std::time::Duration;
        // Case A: Admin set ImageQuality=2 (High) -> exact falls back, value untouched.
        let (store2, st2) = MemStore::new(Some(2), false);
        let gate2 = super::ImageQualityGate::new(store2);
        let g = gate2.enter_exact(Duration::from_secs(1)).await.unwrap();
        assert!(!g.exact_enabled);
        drop(g);
        {
            let s = st2.lock().unwrap();
            assert_eq!(s.iq, Some(2));
            assert!(!s.managed);
            assert_eq!(s.writes, 0);
            assert_eq!(s.deletes, 0);
        }

        // Case B: Admin set ImageQuality=1 -> exact works, value NOT deleted on release.
        let (store1, st1) = MemStore::new(Some(1), false);
        let gate1 = super::ImageQualityGate::new(store1);
        let g = gate1.enter_exact(Duration::from_secs(1)).await.unwrap();
        assert!(g.exact_enabled);
        drop(g);
        {
            let s = st1.lock().unwrap();
            assert_eq!(s.iq, Some(1));
            assert!(!s.managed);
            assert_eq!(s.writes, 0);
            assert_eq!(s.deletes, 0);
        }
    }

    #[tokio::test]
    async fn many_exact_starts_in_a_row_cannot_starve_waiting_h264() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let (store, st) = MemStore::new(None, false);
        let gate = super::ImageQualityGate::new(store);
        let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

        // Exact #1 is currently starting.
        let g_first = gate.enter_exact(Duration::from_secs(1)).await.unwrap();
        order.lock().unwrap().push("exact_initial");

        // Full desktop H.264 start arrives and waits behind Exact #1.
        let gate_h = Arc::clone(&gate);
        let st_h = Arc::clone(&st);
        let order_h = Arc::clone(&order);
        let h_task = tokio::spawn(async move {
            let g_h = gate_h.enter_h264(Duration::from_secs(2)).await.unwrap();
            assert_eq!(st_h.lock().unwrap().iq, None, "H.264 must see ImageQuality absent");
            order_h.lock().unwrap().push("h264");
            tokio::time::sleep(Duration::from_millis(25)).await;
            drop(g_h);
        });

        // Give H.264 time to register in waiting_h264.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Five new exact starts arrive in a row while H.264 is waiting:
        // NONE of them may jump ahead of the waiting H.264 start.
        let mut exact_tasks = Vec::new();
        for _ in 0..5 {
            let gate_e = Arc::clone(&gate);
            let order_e = Arc::clone(&order);
            exact_tasks.push(tokio::spawn(async move {
                let g_e = gate_e.enter_exact(Duration::from_secs(2)).await.unwrap();
                order_e.lock().unwrap().push("exact_after");
                drop(g_e);
            }));
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
        // Release Exact #1 -> H.264 MUST run next, strictly before all 5 queued exact starts.
        drop(g_first);

        h_task.await.unwrap();
        for t in exact_tasks {
            t.await.unwrap();
        }

        let seq = order.lock().unwrap().clone();
        assert_eq!(seq.len(), 7);
        assert_eq!(seq[0], "exact_initial");
        assert_eq!(seq[1], "h264", "waiting H.264 must run before queued exact starts, got {seq:?}");
        assert!(seq[2..].iter().all(|&x| x == "exact_after"));
        assert_eq!(st.lock().unwrap().iq, None);
    }
}

#[cfg(test)]
mod start_settings_tests {
    use super::*;

    #[test]
    fn rights_are_put_back_only_where_the_profile_cannot_load() {
        let user = "S-1-5-21-1-2-3-1001";
        for fine in [
            format!("O:SYD:AI(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;FA;;;{user})"),
            // Through groups only, or by a mask.
            "D:P(A;;FA;;;BA)(A;;FA;;;BU)".to_string(),
            format!("D:(A;;0x1f01ff;;;SY)(A;;0x1f01ff;;;{user})"),
            // A refusal to delete is no hindrance, nor one for somebody else.
            format!("D:(D;;SD;;;WD)(D;;FA;;;S-1-5-21-9-9-9-1)(A;;FA;;;SY)(A;;FA;;;{user})"),
            "O:SYG:SY".to_string(),
        ] {
            assert!(!profile_is_shut_out(&fine, user), "{fine}");
            assert_eq!(repaired_rights(&fine, user, false), None);
        }
        // As `icacls /inheritance:r /grant Everyone:R /deny SYSTEM:F` leaves it.
        let broken = format!("O:{user}D:PAI(D;;FA;;;SY)(D;;FA;;;BA)(D;;FA;;;S-1-5-21-9-9-9-1)(A;;FR;;;WD)");
        assert!(profile_is_shut_out(&broken, user));
        assert_eq!(
            repaired_rights(&broken, user, false),
            Some(format!("D:PAI(D;;FA;;;S-1-5-21-9-9-9-1)(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{user})(A;;FR;;;WD)"))
        );
        // Only the account's own rights gone: a temporary profile all the same.
        let own = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";
        assert!(profile_is_shut_out(own, user));
        assert_eq!(repaired_rights(own, user, false), Some(format!("D:P(A;;FA;;;{user})(A;;FA;;;SY)(A;;FA;;;BA)")));
        // An entry for children only does not count.
        let left_out = format!("D:P(A;OICIIO;FA;;;SY)(A;OICI;FA;;;{user})");
        let repaired = repaired_rights(&left_out, user, true).unwrap();
        assert!(repaired.starts_with("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"), "{repaired}");
        assert_eq!(repaired.matches(user).count(), 1);
        assert_eq!(repaired_rights(&repaired, user, true), None);
        assert!(profile_is_shut_out(&format!("D:(A;;FA;;;SY)(A;;FA;;;{user})(D;;DC;;;WD)"), user));
    }

    #[test]
    fn only_a_session_made_for_the_connection_can_be_ended() {
        let now = [(3, 100), (4, 250)];
        assert_eq!(made_for(&[], 200, &now), [4]);
        // It had a session: the connection comes back to it, whatever else shows.
        assert!(made_for(&[3], 200, &now).is_empty());
        // Signed in before the connection, though the list at that moment lacked it.
        assert!(made_for(&[], 300, &now).is_empty());
        assert!(made_for(&[], 200, &[(5, 0)]).is_empty());
    }

    #[test]
    fn a_task_counts_as_the_accounts_only_when_it_could_write_it() {
        let user = "S-1-5-21-1-2-3-1001";
        let other = "S-1-5-21-1-2-3-1002";
        // Made by the account itself, also with rights that keep everyone out.
        assert!(account_could_write(&format!("O:{user}D:PAI(D;;FA;;;SY)(D;;FA;;;BA)(A;;FA;;;{user})"), user));
        assert!(account_could_write(&format!("O:{user}G:{user}D:PAI(A;;FR;;;SY)"), user));
        // Made by an administrator for it.
        assert!(!account_could_write(&format!("O:{other}G:BAD:AI(A;;FR;;;{user})(A;ID;0x1f019f;;;BA)(A;ID;0x1200a9;;;{user})"), user));
        // Or by one, who lets it change the task.
        assert!(account_could_write(&format!("O:BAG:SYD:(A;;FA;;;{user})"), user));
    }

    #[test]
    fn an_administrators_task_without_a_file_stays() {
        // `tasks_without_a_file` finds a task by its registry entry alone
        // (the cache entry itself is always SYSTEM's, which says nothing
        // about who made the task); it is only ever turned off or deleted
        // once `sign_in_task` also says its own Principal is the account's,
        // whether or not a file backs it.
        const PROGRAM: &str = "<Exec><Command>x.exe</Command></Exec>";
        let admins_task = "<Task><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Principals>\
                            <Principal id=\"Author\"><UserId>admin</UserId><LogonType>InteractiveToken</LogonType></Principal>\
                            </Principals><Settings><Enabled>true</Enabled></Settings><Actions Context=\"Author\">{PROGRAM}</Actions></Task>"
            .replace("{PROGRAM}", PROGRAM);
        assert!(!sign_in_task(&admins_task, |id| id == "anita", |class| class == "{machine}"));
    }

    #[test]
    fn a_normal_settings_key_is_not_shut_out() {
        // As a real account's own profile reports it once Windows has resolved
        // ownership (not the Default template, which still says CREATOR OWNER):
        // the read of its rights must not itself refuse the account.
        let sid = "S-1-5-21-1-2-3-1001";
        let rights = format!("O:BAD:PAI(A;OICI;KR;;;RC)(A;OICI;KA;;;SY)(A;OICI;KA;;;BA)(A;OICI;KA;;;{sid})(A;;KR;;;AC)");
        assert!(!profile_is_shut_out(&rights, sid), "{rights}");
    }

    #[test]
    fn a_fileless_locked_task_is_deleted_only_when_the_account_could_write_it() {
        // F1: a task whose file is gone AND whose XML cannot even be opened
        // (locked out an administrator too) is still only ever destroyed
        // once its own security descriptor shows the account could have
        // made it; Windows' or another account's stays, left as a problem.
        let user = "S-1-5-21-1-2-3-1001";
        let its_own = format!("O:{user}D:PAI(A;;FA;;;{user})(A;;FA;;;SY)");
        assert!(account_could_write(&its_own, user));
        let system_and_admins_only = "O:SYG:SYD:PAI(A;;FA;;;SY)(A;;FA;;;BA)";
        assert!(!account_could_write(system_and_admins_only, user));
    }

    #[test]
    fn only_the_accounts_own_sign_in_tasks_are_turned_off() {
        const PROGRAM: &str = "<Exec><Command>x.exe</Command></Exec>";
        let task = |who: &str, logon: &str, on: &str, action: &str| {
            format!(
                "<Task><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Principals><Principal id=\"Author\">\
                 <UserId>{who}</UserId><LogonType>{logon}</LogonType></Principal></Principals><Settings><Enabled>{on}</Enabled></Settings>\
                 <Actions Context=\"Author\">{action}</Actions></Task>"
            )
        };
        let found = |who: &str, logon: &str, on: &str, action: &str| {
            sign_in_task(&task(who, logon, on, action), |id| id == "anita", |class| class == "{machine}")
        };
        assert!(found("anita", "InteractiveToken", "true", PROGRAM));
        assert!(!found("ravi", "InteractiveToken", "true", PROGRAM));
        assert!(!found("anita", "Password", "true", PROGRAM));
        assert!(!found("anita", "S4U", "true", PROGRAM));
        // Still runs in the open session without a stored password.
        assert!(found("anita", "InteractiveTokenOrPassword", "true", PROGRAM));
        assert!(!found("anita", "InteractiveToken", "false", PROGRAM));
        // A component: Windows' own are left, one the account registered is not.
        let component = |class: &str| format!("<ComHandler><ClassId>{class}</ClassId></ComHandler>");
        assert!(!found("anita", "InteractiveToken", "true", &component("{machine}")));
        assert!(found("anita", "InteractiveToken", "true", &component("{own}")));
        // A program beside a component is the account's choice, however the
        // action is written.
        for program in [PROGRAM, "<Exec id=\"a\"><Command>x.exe</Command></Exec>"] {
            assert!(found("anita", "InteractiveToken", "true", &format!("{program}{}", component("{machine}"))));
        }
        let both = format!("{}{}", component("{machine}"), component("{own}"));
        assert!(found("anita", "InteractiveToken", "true", &both));
    }

    #[test]
    fn which_accounts_still_need_protecting() {
        // Restricted by an earlier version: the policies it cannot remove.
        assert!(restricted_unsealed(Some(1), true));
        // Done already.
        assert!(!restricted_unsealed(Some(SEAL), true));
        // A full desktop, or one somebody else gave a single policy.
        assert!(!restricted_unsealed(None, false));
        assert!(!restricted_unsealed(None, true));
        assert!(!restricted_unsealed(Some(1), false));
    }
}
