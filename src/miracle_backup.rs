//! Miracle's backup folder (`X:\MIR90BACKUP`): an account that has a Miracle app
//! may write backups into it and see their names, but may not open them.
//!
//! Miracle runs as the user's own Windows account, so whatever the program may
//! do there, the person may too. Before a backup, Miracle writes a test file
//! ([`PROBE`]), lists the folder and deletes that file. The account therefore
//! gets the rights to list the folder, add a file, write over one (a company's
//! backup always has the same name) and delete what it made itself, and nothing
//! that reads a file or deletes someone else's.
//!
//! The folder's permissions before the portal changed them are stored, and the
//! new ones are always worked out from those, so taking the last account away
//! puts the folder back.
// Permissions are only set on Windows; elsewhere the module is mostly idle.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

#[cfg(windows)]
use std::collections::{BTreeSet, HashMap, HashSet};

#[cfg(windows)]
use crate::db;
use crate::{host, models::App};

/// The account's rights on the folder and its day folders (`Sun`...): list, and
/// make files and folders. (Reading attributes comes with listing, and Windows
/// lets everyone pass through folders.)
const FOLDER_RIGHTS: u32 = LIST | ADD_FILE | ADD_FOLDER | SYNCHRONIZE;
/// The account's rights on every file: exactly Windows' "generic write", which
/// is what writing over a backup asks for. No reading, no deleting.
const FILE_RIGHTS: u32 = ADD_FILE | ADD_FOLDER | WRITE_EA | WRITE_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;

// Windows' file rights. On a file ADD_FILE is "write data", ADD_FOLDER "append".
const LIST: u32 = 0x1;
const ADD_FILE: u32 = 0x2;
const ADD_FOLDER: u32 = 0x4;
const WRITE_EA: u32 = 0x10;
const READ_ATTRIBUTES: u32 = 0x80;
const WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;
const READ_CONTROL: u32 = 0x2_0000;
const SYNCHRONIZE: u32 = 0x10_0000;

/// The file Miracle makes to try the folder. It asks to read it back too, so
/// one that was left behind would stop every account without read access.
pub const PROBE: &str = "a_a_a_a_a_a_a_a_a_a.txt";
/// A probe file older than this was left behind (Miracle keeps it for
/// milliseconds).
const PROBE_STALE: std::time::Duration = std::time::Duration::from_secs(5);

/// The name of Miracle's backup folder for a program version (9.x: MIR90BACKUP).
fn folder_name(major: u32) -> String {
    format!("MIR{major}0BACKUP")
}

/// The version in an install folder's name: "Miracle9070" is version 9.
fn major_from_folder(dir: &str) -> Option<u32> {
    let name = dir.trim_end_matches('\\').rsplit('\\').next()?.to_lowercase();
    let digits = name.strip_prefix("miracle")?.trim_start_matches([' ', '-', '_']);
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    (digits.len() == 4).then(|| digits[..1].parse().ok()).flatten()
}

/// "C:" of "C:\Miracle9070"; `None` for network or relative paths.
fn drive_of(path: &str) -> Option<String> {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        .then(|| path[..2].to_uppercase())
}

/// Whether `path` is `dir` or lies inside it (Windows paths, any case).
fn within(path: &str, dir: &str) -> bool {
    let norm = |p: &str| format!("{}\\", p.trim_end_matches('\\').to_lowercase());
    norm(path).starts_with(&norm(dir))
}

/// Why a folder may not be used as a backup folder. `system` folders may not be
/// touched at all; `in_use` ones (the program and company folders) need more
/// rights than a backup folder gives.
fn refusal(folder: &str, system: &[String], in_use: &[String]) -> Option<String> {
    let folder = folder.trim_end_matches('\\');
    if drive_of(folder).is_none() || folder.len() <= 3 || folder.split('\\').any(|p| p == "..") {
        return Some(format!("Choose a folder on this computer, not a whole drive ({folder})."));
    }
    if system.iter().any(|s| within(folder, s) || within(s, folder)) {
        return Some(format!("A Windows folder can't be the backup folder ({folder})."));
    }
    if in_use.iter().any(|d| within(folder, d) || within(d, folder)) {
        return Some(format!(
            "The backup folder must be separate from Miracle's program and company folders ({folder})."
        ));
    }
    None
}

/// The backup folders Miracle would use when started as `program` on the company
/// folder `work_dir`: on the program's drive, and on the company folder's drive
/// when one is already there. Empty when it can't be told. May not exist yet.
#[cfg(windows)]
pub fn detect(program: &str, work_dir: Option<&str>) -> Vec<String> {
    let mut exe = program.trim().trim_matches('"').replace('/', "\\");
    if exe.to_lowercase().ends_with(".lnk") {
        match crate::win::resolve_shortcut(std::path::Path::new(&exe)) {
            Ok((target, _, _)) => exe = target,
            Err(_) => return Vec::new(),
        }
    }
    let path = std::path::Path::new(&exe);
    let is_miracle = path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("miracle.exe"));
    if !is_miracle || !path.is_file() {
        return Vec::new();
    }
    let folder = exe.rsplit_once('\\').map(|(dir, _)| dir).unwrap_or_default();
    let Some(major) = crate::win::file_major_version(path).or_else(|| major_from_folder(folder)) else {
        return Vec::new();
    };
    let Some(drive) = drive_of(&exe) else { return Vec::new() };
    let name = folder_name(major);
    let mut found = vec![format!("{drive}\\{name}")];
    if let Some(other) = work_dir.and_then(drive_of).filter(|d| *d != drive) {
        let there = format!("{other}\\{name}");
        if std::path::Path::new(&there).is_dir() {
            found.push(there);
        }
    }
    found
}

#[cfg(not(windows))]
pub fn detect(_program: &str, _work_dir: Option<&str>) -> Vec<String> {
    Vec::new()
}

#[cfg(windows)]
/// The folders for one app: the one the administrator picked, else detected.
fn folders(app: &App) -> Vec<String> {
    match app.backup_dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => vec![dir.replace('/', "\\").trim_end_matches('\\').to_string()],
        None => detect(app.program.as_deref().unwrap_or_default(), app.work_dir.as_deref()),
    }
}

#[cfg(windows)]
fn is_miracle(app: &App) -> bool {
    app.profile.as_deref() == Some(host::PROFILE_MIRACLE)
        && app.program.as_deref().is_some_and(|p| !p.trim().is_empty())
}

/// Windows folders, which are never touched.
fn system_folders() -> Vec<String> {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .chain([format!("{drive}\\Users")])
        .collect()
}

/// Check the folder an administrator picked for an app.
pub fn check_chosen(dir: &str, program: Option<&str>, work_dir: Option<&str>) -> Result<(), String> {
    let program_dir = program
        .map(|p| p.trim().trim_matches('"').replace('/', "\\"))
        .filter(|p| p.to_lowercase().ends_with(".exe"))
        .and_then(|p| p.rsplit_once('\\').map(|(d, _)| d.to_string()));
    let in_use: Vec<String> = program_dir.into_iter().chain(work_dir.map(|w| w.replace('/', "\\"))).collect();
    match refusal(&dir.trim().replace('/', "\\"), &system_folders(), &in_use) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// One entry of a permission list in Windows' text form (SDDL).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ace {
    kind: String,
    flags: String,
    rights: String,
    /// What follows the rights: object ids, account, and any condition.
    rest: String,
}

impl Ace {
    fn allow(flags: &str, rights: impl Into<String>, sid: &str) -> Self {
        Ace { kind: "A".into(), flags: flags.into(), rights: rights.into(), rest: format!(";;{sid}") }
    }

    fn sid(&self) -> &str {
        self.rest.split(';').nth(2).unwrap_or_default()
    }

    fn inherited(&self) -> bool {
        self.flags.contains("ID")
    }

    /// The same entry, set on the folder itself.
    fn own(&self) -> Self {
        Ace { flags: self.flags.replace("ID", ""), ..self.clone() }
    }

    fn text(&self) -> String {
        format!("({};{};{};{})", self.kind, self.flags, self.rights, self.rest)
    }
}

/// A folder's permission list: whether it stopped taking its parent's, and the
/// entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Acl {
    protected: bool,
    aces: Vec<Ace>,
}

impl Acl {
    /// Read the `D:` part of a security descriptor's text form.
    fn parse(sddl: &str) -> Acl {
        let dacl = sddl.find("D:").map(|i| &sddl[i + 2..]).unwrap_or_default();
        let start = dacl.find('(').unwrap_or(dacl.len());
        let mut acl = Acl { protected: dacl[..start].contains('P'), aces: Vec::new() };
        let (mut depth, mut from) = (0u32, 0);
        for (i, c) in dacl.char_indices().skip(start) {
            match c {
                '(' => {
                    if depth == 0 {
                        from = i + 1;
                    }
                    depth += 1;
                }
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let mut parts = dacl[from..i].splitn(4, ';').map(str::to_string);
                        let mut next = || parts.next().unwrap_or_default();
                        acl.aces.push(Ace { kind: next(), flags: next(), rights: next(), rest: next() });
                    }
                }
                // The list of who is audited starts here.
                'S' if depth == 0 => break,
                _ => {}
            }
        }
        acl
    }

    fn text(&self) -> String {
        let flags = if self.protected { "P" } else { "" };
        format!("D:{flags}{}", self.aces.iter().map(Ace::text).collect::<String>())
    }

    /// Whether the portal closed this folder: its mark is the limit it puts on
    /// what a file's owner may do.
    fn locked_by_us(&self) -> bool {
        self.protected && self.aces.iter().any(|a| a.sid() == "OW")
    }
}

/// Everyone, signed-in users, Users, interactive users.
const BROAD: [&str; 4] = ["WD", "AU", "BU", "IU"];

/// Who the closed folder is for.
#[derive(Default)]
struct Who {
    /// Accounts with a Miracle app: the backup rights.
    writers: Vec<String>,
    /// Accounts that use this computer themselves: they keep what the folder
    /// gave everyone.
    keepers: Vec<String>,
    /// Restricted accounts without a Miracle app: nothing.
    shut_out: Vec<String>,
    admins: Vec<String>,
}

/// The permission list of a backup folder, worked out from the one it had.
fn closed(original: &Acl, who: &Who) -> Acl {
    let named = |sid: &str| {
        BROAD.contains(&sid)
            || ["BA", "SY", "CO", "OW"].contains(&sid)
            || [&who.writers, &who.shut_out, &who.admins].iter().any(|l| l.iter().any(|s| s == sid))
    };
    // Refusals come first, as Windows expects.
    let mut aces: Vec<Ace> = original
        .aces
        .iter()
        .filter(|a| a.kind.ends_with('D') && !["CO", "OW"].contains(&a.sid()))
        .map(Ace::own)
        .collect();
    for sid in ["BA", "SY"].into_iter().chain(who.admins.iter().map(String::as_str)) {
        aces.push(Ace::allow("OICI", "FA", sid));
    }
    // Without this, whoever made a file could give themselves the right to read it.
    aces.push(Ace::allow("OICI", hex(READ_ATTRIBUTES | SYNCHRONIZE), "OW"));
    aces.extend(original.aces.iter().filter(|a| !a.kind.ends_with('D') && !named(a.sid())).map(Ace::own));
    let broad = original.aces.iter().filter(|a| !a.kind.ends_with('D') && BROAD.contains(&a.sid()));
    for entry in broad {
        for sid in &who.keepers {
            let ace = Ace { rest: format!(";;{sid}"), ..entry.own() };
            if !aces.contains(&ace) {
                aces.push(ace);
            }
        }
    }
    if !who.writers.is_empty() {
        // Whoever made a file may delete it (Miracle's test file).
        aces.push(Ace::allow("OIIO", hex(DELETE), "CO"));
    }
    for sid in &who.writers {
        aces.push(Ace::allow("CI", hex(FOLDER_RIGHTS), sid));
        aces.push(Ace::allow("OIIO", hex(FILE_RIGHTS), sid));
    }
    Acl { protected: true, aces }
}

/// The permission list to give a folder back: its own entries, and its
/// parent's again unless it had stopped taking them.
fn restored(original: &Acl) -> Acl {
    let aces = original.aces.iter().filter(|a| original.protected || !a.inherited()).map(Ace::own).collect();
    Acl { protected: original.protected, aces }
}

fn hex(rights: u32) -> String {
    format!("0x{rights:x}")
}

/// The part of an account's SID naming who made it (a computer or a domain).
fn issuer(sid: &str) -> &str {
    sid.rsplit_once('-').map_or(sid, |(issuer, _)| issuer)
}

/// Delete Miracle's test file from `folder` if it was left there.
fn remove_stale_probe(folder: &std::path::Path) -> bool {
    let probe = folder.join(PROBE);
    let stale = std::fs::symlink_metadata(&probe)
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .is_some_and(|t| t.elapsed().is_ok_and(|age| age >= PROBE_STALE));
    stale && std::fs::remove_file(&probe).is_ok()
}

/// Clear left-over test files from every backup folder the portal looks after.
#[cfg(windows)]
pub async fn sweep(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    for folder in db::backup_folders(pool).await? {
        if remove_stale_probe(std::path::Path::new(&folder.folder)) {
            tracing::info!("removed a left-over Miracle test file from {}", folder.folder);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub async fn sweep(_pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    Ok(())
}

/// One account's rights on one folder, as recorded in the database.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Grant {
    pub account: String,
    pub sid: String,
    pub folder: String,
}

/// A folder the portal closed, with the permissions it had before ("" when
/// that is not known: it then goes back to taking its parent's).
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Folder {
    pub folder: String,
    pub original: String,
}

/// Bring the backup folders in line with who has a Miracle app now. `repair`
/// writes the permissions even if they look right (at start and after a change,
/// in case the last run stopped half way); otherwise only when they differ.
#[cfg(windows)]
pub async fn sync(pool: &sqlx::SqlitePool, repair: bool) -> anyhow::Result<()> {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = ONE_AT_A_TIME.lock().await;

    let apps = db::list_apps(pool).await?;
    let mut users = Vec::new();
    for user in db::list_users(pool).await? {
        let mine: Vec<App> = db::apps_for_user(pool, user.id).await?.into_iter().filter(is_miracle).collect();
        users.push((user.win_username.clone(), mine));
    }
    let grants = db::backup_grants(pool).await?;
    let folders = db::backup_folders(pool).await?;
    // Nothing to do, and no need to look at any account.
    if grants.is_empty() && folders.is_empty() && users.iter().all(|(_, a)| a.is_empty()) {
        return Ok(());
    }

    let plan = tokio::task::spawn_blocking(move || plan(&users, &apps, &grants, folders)).await?;
    let restricted = restricted_accounts(&plan.others).await;
    let mut errors = plan.errors.clone();
    for job in plan.jobs {
        // What the folder had is stored before it is changed, once.
        let original = match &job.original {
            Some(original) => original.clone(),
            None if job.writers.is_empty() => String::new(),
            None => match prepare(&job.folder) {
                Ok(original) => {
                    db::add_backup_folder(pool, &job.folder, &original).await?;
                    original
                }
                Err(e) => {
                    errors.push(format!("{e:#}"));
                    continue;
                }
            },
        };
        let mut who = Who { writers: job.writers.iter().map(|g| g.sid.clone()).collect(), ..Who::default() };
        who.admins = host::admin_accounts();
        for (name, sid) in &plan.others {
            if who.writers.contains(sid) || who.admins.contains(sid) {
                continue;
            }
            match restricted.contains(name) {
                true => who.shut_out.push(sid.clone()),
                false => who.keepers.push(sid.clone()),
            }
        }
        let folder = job.folder.clone();
        let done = tokio::task::spawn_blocking(move || apply(&folder, &original, &who, repair)).await?;
        if let Err(e) = done {
            errors.push(format!("{e:#}"));
            continue;
        }
        db::remove_backup_grants(pool, &job.folder).await?;
        for grant in &job.writers {
            db::add_backup_grant(pool, grant).await?;
        }
        if job.writers.is_empty() {
            db::remove_backup_folder(pool, &job.folder).await?;
            tracing::info!("gave the Miracle backup folder {} its permissions back", job.folder);
        }
    }
    match errors.first() {
        Some(e) => anyhow::bail!("{e}"),
        None => Ok(()),
    }
}

#[cfg(not(windows))]
pub async fn sync(_pool: &sqlx::SqlitePool, _repair: bool) -> anyhow::Result<()> {
    Ok(())
}

/// What one folder should become.
#[cfg(windows)]
struct Job {
    folder: String,
    /// Stored permissions, when the portal already closed it.
    original: Option<String>,
    /// Empty: give the folder back.
    writers: Vec<Grant>,
}

#[cfg(windows)]
#[derive(Default)]
struct Plan {
    jobs: Vec<Job>,
    /// Every account that may use this computer, as (name, SID).
    others: Vec<(String, String)>,
    errors: Vec<String>,
}

#[cfg(windows)]
fn plan(users: &[(String, Vec<App>)], all_apps: &[App], recorded: &[Grant], stored: Vec<Folder>) -> Plan {
    let admins = host::admin_accounts();
    let system = system_folders();
    // Company folders and Miracle's own folders: closing one would stop Miracle.
    let in_use: Vec<String> = all_apps
        .iter()
        .flat_map(|a| {
            let program = a.program.as_deref().map(|p| p.trim().trim_matches('"').replace('/', "\\"));
            let program_dir = program
                .filter(|p| p.to_lowercase().ends_with(".exe"))
                .and_then(|p| p.rsplit_once('\\').map(|(d, _)| d.to_string()));
            [a.work_dir.clone().map(|w| w.replace('/', "\\")), program_dir]
        })
        .flatten()
        // A drive root holds everything, backup folder included: not a clash.
        .filter(|d| d.trim_end_matches('\\').len() > 2)
        .collect();

    let mut plan = Plan::default();
    let mut wanted: HashMap<(String, String), Grant> = HashMap::new();
    // Accounts with a Miracle app whose folder can't be told right now (the
    // program moved, a drive is away): keep what they have.
    let mut unsure: HashSet<String> = HashSet::new();
    for (account, apps) in users {
        if apps.is_empty() {
            continue;
        }
        let sid = match crate::win::user_info(account) {
            Ok(Some(user)) => user.sid,
            _ => continue, // no such Windows account (yet)
        };
        if admins.contains(&sid) {
            continue; // administrators keep full access
        }
        for app in apps {
            let found = folders(app);
            if found.is_empty() {
                unsure.insert(sid.clone());
            }
            for folder in found {
                match refusal(&folder, &system, &in_use) {
                    Some(why) => plan.errors.push(why),
                    None => {
                        let grant = Grant { account: account.clone(), sid: sid.clone(), folder };
                        wanted.insert((grant.sid.clone(), grant.folder.to_lowercase()), grant);
                    }
                }
            }
        }
    }
    for old in recorded.iter().filter(|g| unsure.contains(&g.sid)) {
        wanted.entry((old.sid.clone(), old.folder.to_lowercase())).or_insert_with(|| old.clone());
    }

    let paths: BTreeSet<String> = wanted.keys().map(|(_, f)| f.clone()).chain(stored.iter().map(|f| f.folder.to_lowercase())).collect();
    for path in paths {
        let known = stored.iter().find(|f| f.folder.eq_ignore_ascii_case(&path));
        let mut writers: Vec<Grant> = wanted.values().filter(|g| g.folder.eq_ignore_ascii_case(&path)).cloned().collect();
        writers.sort_by(|a, b| a.sid.cmp(&b.sid));
        let folder = match (known, writers.first()) {
            (Some(f), _) => f.folder.clone(),
            (None, Some(g)) => g.folder.clone(),
            (None, None) => continue,
        };
        plan.jobs.push(Job { folder, original: known.map(|f| f.original.clone()), writers });
    }
    plan.others = other_accounts(&mut plan.errors);
    plan
}

/// Every account that may sign in here: the local ones that are switched on,
/// and any other (a work or domain account) that has signed in before.
#[cfg(windows)]
fn other_accounts(errors: &mut Vec<String>) -> Vec<(String, String)> {
    let names = crate::win::user_names().unwrap_or_else(|e| {
        errors.push(format!("{e:#}"));
        Vec::new()
    });
    let mut known = HashSet::new();
    let mut accounts = Vec::new();
    for name in names {
        if let Ok(Some(user)) = crate::win::user_info(&name) {
            known.insert(user.sid.clone());
            if user.enabled() {
                accounts.push((user.name, user.sid));
            }
        }
    }
    // This computer's own accounts share the part before the last number, so a
    // profile with it that is not listed belongs to a deleted account.
    let here: HashSet<String> = known.iter().map(|s| issuer(s).to_string()).collect();
    for sid in crate::win::profile_sids() {
        if !here.contains(issuer(&sid)) {
            accounts.push((String::new(), sid));
        }
    }
    accounts
}

/// The accounts the portal restricts to one program: they can't use Miracle
/// outside it, so they need nothing the folder used to give everyone.
#[cfg(windows)]
async fn restricted_accounts(accounts: &[(String, String)]) -> HashSet<String> {
    let mut restricted = HashSet::new();
    for (name, _) in accounts.iter().filter(|(name, _)| !name.is_empty()) {
        match host::desktop_mode_cached(name).await {
            Ok(mode) if mode != "app" => {}
            // Unknown counts as restricted: never open the folder on a guess.
            _ => {
                restricted.insert(name.clone());
            }
        }
    }
    restricted
}

/// Make the folder if Miracle hasn't yet, and read the permissions it has
/// before the portal touches them.
#[cfg(windows)]
fn prepare(folder: &str) -> anyhow::Result<String> {
    std::fs::create_dir_all(folder).map_err(|e| anyhow::anyhow!("Could not make the folder {folder}: {e}"))?;
    let now = read_acl(folder)?;
    // Closed by an earlier install whose record is gone: nothing to go back to.
    Ok(if now.locked_by_us() { String::new() } else { now.text() })
}

#[cfg(windows)]
fn read_acl(folder: &str) -> anyhow::Result<Acl> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    // Anyone may make folders on a drive root: never follow a link planted there.
    if std::fs::symlink_metadata(folder)?.file_attributes() & REPARSE_POINT != 0 {
        anyhow::bail!("{folder} is a link to another folder, so its permissions were left alone.");
    }
    Ok(Acl::parse(&crate::win::dacl_sddl(std::path::Path::new(folder))?))
}

/// Close the folder for the accounts in `who`, or with no writers give it back.
#[cfg(windows)]
fn apply(folder: &str, original: &str, who: &Who, repair: bool) -> anyhow::Result<()> {
    let back = who.writers.is_empty();
    if !std::path::Path::new(folder).exists() {
        if back {
            return Ok(()); // nothing left to give back
        }
        std::fs::create_dir_all(folder).map_err(|e| anyhow::anyhow!("Could not make the folder {folder}: {e}"))?;
    }
    let now = read_acl(folder)?;
    let original = if original.is_empty() { Acl::default() } else { Acl::parse(original) };
    let next = if back { restored(&original) } else { closed(&original, who) };
    if !repair && !back && crate::win::sddl_aces(&next.text())? == crate::win::sddl_aces(&now.text())? {
        return Ok(());
    }
    crate::win::set_dacl(std::path::Path::new(folder), &next.text(), next.protected)?;
    tracing::info!("set the permissions of the Miracle backup folder {folder}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_name_follows_the_major_version() {
        assert_eq!(folder_name(9), "MIR90BACKUP");
        assert_eq!(major_from_folder(r"C:\Miracle9070"), Some(9));
        assert_eq!(major_from_folder(r"D:\Apps\Miracle 8010\"), Some(8));
        assert_eq!(major_from_folder(r"C:\Miracle"), None);
        assert_eq!(major_from_folder(r"C:\Miracle9070 (Copy)"), Some(9));
        assert_eq!(major_from_folder(r"C:\Accounts"), None);
    }

    #[test]
    fn drives_of_paths() {
        assert_eq!(drive_of(r"d:\Miracle9070"), Some("D:".into()));
        assert_eq!(drive_of(r"\\server\share\x"), None);
        assert_eq!(drive_of("MIR90BACKUP"), None);
    }

    #[test]
    fn unsafe_folders_are_refused() {
        let system = vec![r"C:\Windows".to_string(), r"C:\Users".to_string()];
        let in_use = vec![r"C:\Miracle9070".to_string(), r"C:\Companies\One".to_string()];
        let no = |f: &str| refusal(f, &system, &in_use).is_some();
        assert!(!no(r"C:\MIR90BACKUP"));
        assert!(!no(r"D:\MIR90BACKUP\"));
        assert!(!no(r"C:\Companies\Backups"));
        assert!(no(r"C:\"));
        assert!(no(r"C:\windows\Temp"));
        assert!(no(r"C:\Users\someone\Desktop"));
        assert!(no(r"C:\Companies"));
        assert!(no(r"C:\companies\one\backup"));
        assert!(no(r"C:\Miracle9070"));
        assert!(no(r"C:\MIR90BACKUP\..\Windows"));
        assert!(no(r"\\server\share"));
        assert!(no("backups"));
    }

    const INHERITED: &str = "O:BAG:SYD:AI(A;OICIID;FA;;;BA)(A;OICIID;FA;;;SY)(A;OICIID;0x1200a9;;;BU)\
        (A;ID;0x1301bf;;;AU)(A;OICIIOID;SDGXGWGR;;;AU)(A;OICIIOID;GA;;;CO)";

    fn who() -> Who {
        Who {
            writers: vec!["S-1-5-21-1-2-3-1001".into()],
            keepers: vec!["S-1-5-21-1-2-3-1002".into()],
            shut_out: vec!["S-1-5-21-1-2-3-1003".into()],
            admins: vec!["S-1-5-21-1-2-3-500".into()],
        }
    }

    fn of<'a>(acl: &'a Acl, sid: &str) -> Vec<&'a Ace> {
        acl.aces.iter().filter(|a| a.sid() == sid).collect()
    }

    #[test]
    fn rights_are_the_documented_ones() {
        assert_eq!(FOLDER_RIGHTS, 0x100007);
        assert_eq!(FILE_RIGHTS, 0x120116);
        assert_eq!(FOLDER_RIGHTS & (DELETE | 0x40 | 0x40000 | 0x80000), 0);
        // Files: no "read data", no delete, no changing permissions or owner.
        assert_eq!(FILE_RIGHTS & (LIST | DELETE | 0x40000 | 0x80000), 0);
    }

    #[test]
    fn permission_lists_read_and_write_back() {
        let acl = Acl::parse(INHERITED);
        assert!(!acl.protected);
        assert_eq!(acl.aces.len(), 6);
        assert_eq!(acl.aces[3], Ace::allow("ID", "0x1301bf", "AU"));
        assert_eq!(Acl::parse(&acl.text()).aces, acl.aces);
        let conditional = r#"D:P(XA;;FA;;;WD;(@USER.x == "a(b)"))(A;;FA;;;BA)S:(AU;FA;FA;;;WD)"#;
        let acl = Acl::parse(conditional);
        assert!(acl.protected);
        assert_eq!(acl.aces.len(), 2);
        assert_eq!(acl.aces[0].sid(), "WD");
    }

    #[test]
    fn a_closed_folder_gives_each_kind_of_account_its_share() {
        let next = closed(&Acl::parse(INHERITED), &who());
        assert!(next.protected && next.locked_by_us());
        for broad in BROAD {
            assert!(of(&next, broad).is_empty(), "{broad}");
        }
        assert_eq!(
            of(&next, "S-1-5-21-1-2-3-1001"),
            [&Ace::allow("CI", "0x100007", "S-1-5-21-1-2-3-1001"), &Ace::allow("OIIO", "0x120116", "S-1-5-21-1-2-3-1001")]
        );
        assert_eq!(of(&next, "CO"), [&Ace::allow("OIIO", "0x10000", "CO")]);
        // Someone who uses the computer keeps what everyone had, inheritance and all.
        let kept: Vec<(&str, &str)> = of(&next, "S-1-5-21-1-2-3-1002").iter().map(|a| (&*a.flags, &*a.rights)).collect();
        assert_eq!(kept, [("OICI", "0x1200a9"), ("", "0x1301bf"), ("OICIIO", "SDGXGWGR")]);
        assert!(of(&next, "S-1-5-21-1-2-3-1003").is_empty());
        assert_eq!(of(&next, "S-1-5-21-1-2-3-500").len(), 1);
        // Working it out again changes nothing.
        assert_eq!(closed(&Acl::parse(INHERITED), &who()), next);
    }

    #[test]
    fn entries_set_by_hand_stay_and_refusals_come_first() {
        let original = Acl::parse("D:(A;OICI;FA;;;S-1-5-21-9)(D;OICI;SD;;;WD)(A;OICI;FA;;;S-1-5-21-1-2-3-1001)");
        let next = closed(&original, &who());
        assert_eq!(next.aces[0].kind, "D");
        assert_eq!(of(&next, "S-1-5-21-9").len(), 1);
        // A writer's earlier full control would open the backups.
        assert!(of(&next, "S-1-5-21-1-2-3-1001").iter().all(|a| a.rights != "FA"));
    }

    #[test]
    fn giving_back_returns_the_original() {
        let back = restored(&Acl::parse(INHERITED));
        assert_eq!(back, Acl { protected: false, aces: Vec::new() });
        let own = Acl::parse("D:AI(A;OICI;FA;;;S-1-5-21-9)(A;OICIID;FA;;;BA)");
        assert_eq!(restored(&own).text(), "D:(A;OICI;FA;;;S-1-5-21-9)");
        let cut_off = Acl::parse("D:PAI(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;AU)");
        assert_eq!(restored(&cut_off).text(), "D:P(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;AU)");
    }

    #[test]
    fn only_a_left_over_test_file_is_removed() {
        let dir = std::env::temp_dir().join(format!("ap-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join(PROBE);
        std::fs::write(&probe, "x").unwrap();
        std::fs::write(dir.join("cmp0001.zip"), "x").unwrap();
        assert!(!remove_stale_probe(&dir), "one being used stays");
        let old = std::time::SystemTime::now() - PROBE_STALE * 2;
        std::fs::File::options().write(true).open(&probe).unwrap().set_modified(old).unwrap();
        assert!(remove_stale_probe(&dir));
        assert!(!probe.exists() && dir.join("cmp0001.zip").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
