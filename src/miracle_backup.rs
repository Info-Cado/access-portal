//! Miracle's backup folder (`X:\MIR90BACKUP`): an account that has a Miracle app
//! may write backups into it, but may not list it or open what is in it.
//!
//! Miracle runs as the user's own Windows account, so whatever the program may
//! do there, the person may too. The account therefore gets the rights to add a
//! file and to write over one (a company's backup always has the same name), and
//! nothing that reads, lists, renames or deletes.
// Permissions are only set on Windows; elsewhere the module is mostly idle.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

#[cfg(windows)]
use std::collections::{HashMap, HashSet};

#[cfg(windows)]
use crate::db;
use crate::{host, models::App};

/// The account's rights on the folder and its sub-folders (day folders): make
/// files and folders, pass through. No listing.
#[cfg(windows)]
const FOLDER_RIGHTS: &str = "(CI)(RC,S,WD,AD,WEA,WA,RA,X)";
/// The account's rights on the files: write (Windows also wants "read
/// permissions" and "read attributes" for that). No reading, no deleting.
#[cfg(windows)]
const FILE_RIGHTS: &str = "(OI)(IO)(RC,S,WD,AD,WEA,WA,RA)";
/// The account Miracle's own "backup vault" copies backups as: it keeps reading.
#[cfg(windows)]
const MIRACLE_VAULT_ACCOUNT: &str = "VaultPotectionUser";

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

/// One account's rights on one folder, as recorded in the database.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Grant {
    pub account: String,
    pub sid: String,
    pub folder: String,
}

#[cfg(windows)]
fn key(sid: &str, folder: &str) -> (String, String) {
    (sid.to_string(), folder.to_lowercase())
}

/// Bring the backup folders in line with who has a Miracle app now: grant what
/// is missing (again, so a folder someone reset is repaired), and take away what
/// no app of an account needs any more. Run at start and after every change to
/// users or apps.
#[cfg(windows)]
pub async fn sync(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = ONE_AT_A_TIME.lock().await;

    let apps = db::list_apps(pool).await?;
    let users = db::list_users(pool).await?;
    let mut wanted_apps: Vec<(String, Vec<App>)> = Vec::new();
    for user in &users {
        let mine = db::apps_for_user(pool, user.id).await?.into_iter().filter(is_miracle).collect();
        wanted_apps.push((user.win_username.clone(), mine));
    }
    let recorded = db::backup_grants(pool).await?;
    let (have, records) = (recorded.clone(), apps);
    let outcome = tokio::task::spawn_blocking(move || apply(&wanted_apps, &records, &have)).await?;
    for g in &outcome.granted {
        db::add_backup_grant(pool, g).await?;
    }
    for g in &outcome.revoked {
        db::remove_backup_grant(pool, g).await?;
    }
    match outcome.errors.first() {
        Some(e) => anyhow::bail!("{e}"),
        None => Ok(()),
    }
}

#[cfg(not(windows))]
pub async fn sync(_pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(windows)]
#[derive(Default)]
struct Outcome {
    granted: Vec<Grant>,
    revoked: Vec<Grant>,
    errors: Vec<String>,
}

#[cfg(windows)]
fn apply(wanted_apps: &[(String, Vec<App>)], all_apps: &[App], recorded: &[Grant]) -> Outcome {
    let admins = host::admin_accounts();
    let system = system_folders();
    // Company folders and Miracle's own folders: locking one would stop Miracle.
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

    let mut out = Outcome::default();
    let mut wanted: HashMap<(String, String), Grant> = HashMap::new();
    // Accounts with a Miracle app whose folder can't be told right now (the
    // program moved, a drive is away): keep what they have.
    let mut unsure: HashSet<String> = HashSet::new();
    for (account, apps) in wanted_apps {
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
                    Some(why) => out.errors.push(why),
                    None => {
                        let grant = Grant { account: account.clone(), sid: sid.clone(), folder };
                        wanted.insert(key(&grant.sid, &grant.folder), grant);
                    }
                }
            }
        }
    }
    for old in recorded {
        if wanted.contains_key(&key(&old.sid, &old.folder)) || unsure.contains(&old.sid) {
            continue;
        }
        // A folder that is gone has nothing left to take away.
        let gone = !std::path::Path::new(&old.folder).exists();
        let code = if gone { 0 } else { host::icacls(&[&old.folder, "/remove:g", &format!("*{}", old.sid), "/C", "/Q"]) };
        if code == 0 {
            tracing::info!("removed {}'s access to the Miracle backup folder {}", old.account, old.folder);
            out.revoked.push(old.clone());
        } else {
            out.errors.push(format!("Could not remove {}'s access to {} (icacls {code}).", old.account, old.folder));
        }
    }
    // Lock each folder once; no account is added to one that couldn't be.
    let mut locked: HashMap<String, bool> = HashMap::new();
    for grant in wanted.into_values() {
        let ready = *locked.entry(grant.folder.to_lowercase()).or_insert_with(|| {
            lock(&grant.folder, &admins).map_err(|e| out.errors.push(format!("{e:#}"))).is_ok()
        });
        if !ready {
            continue;
        }
        match add(&grant) {
            Ok(()) => out.granted.push(grant),
            Err(e) => out.errors.push(format!("{e:#}")),
        }
    }
    out
}

/// Make the folder if Miracle hasn't yet, and close it to everyone but
/// administrators (and Miracle's vault account, which only reads).
#[cfg(windows)]
fn lock(folder: &str, admins: &[String]) -> anyhow::Result<()> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    std::fs::create_dir_all(folder).map_err(|e| anyhow::anyhow!("Could not make the folder {folder}: {e}"))?;
    // Anyone may make folders on a drive root: never follow a link planted there.
    if std::fs::symlink_metadata(folder)?.file_attributes() & REPARSE_POINT != 0 {
        anyhow::bail!("{folder} is a link to another folder, so its permissions were left alone.");
    }
    let run = |args: &[&str]| -> anyhow::Result<()> {
        let mut all = vec![folder];
        all.extend_from_slice(args);
        all.extend(["/C", "/Q"]);
        match host::icacls(&all) {
            0 => Ok(()),
            code => anyhow::bail!("Could not set the permissions of {folder} (icacls {code})."),
        }
    };
    // Someone else may have made the folder first, and owners can change permissions.
    run(&["/setowner", "*S-1-5-32-544"])?;
    let mut full: Vec<String> = vec!["*S-1-5-32-544:(OI)(CI)F".into(), "*S-1-5-18:(OI)(CI)F".into()];
    full.extend(admins.iter().map(|sid| format!("*{sid}:(OI)(CI)F")));
    // Without this, whoever made a file could give themselves the right to read it.
    full.push("*S-1-3-4:(OI)(CI)(RA,S)".into());
    if let Ok(Some(vault)) = crate::win::user_info(MIRACLE_VAULT_ACCOUNT) {
        full.push(format!("*{}:(OI)(CI)RX", vault.sid));
    }
    let mut grant = vec!["/grant"];
    grant.extend(full.iter().map(String::as_str));
    run(&grant)?;
    run(&["/inheritance:r"])?;
    // Entries set on the folder itself for everyone, signed-in users, Users and
    // interactive users would undo all this.
    run(&["/remove:g", "*S-1-1-0", "*S-1-5-11", "*S-1-5-32-545", "*S-1-5-4"])
}

/// Give one account its add-only rights (replacing whatever it had there).
#[cfg(windows)]
fn add(grant: &Grant) -> anyhow::Result<()> {
    let sid = format!("*{}", grant.sid);
    host::icacls(&[&grant.folder, "/remove:g", &sid, "/C", "/Q"]);
    let on_folder = format!("{sid}:{FOLDER_RIGHTS}");
    let on_files = format!("{sid}:{FILE_RIGHTS}");
    match host::icacls(&[&grant.folder, "/grant", &on_folder, &on_files, "/C", "/Q"]) {
        0 => {
            tracing::info!("{} may add backups to {}", grant.account, grant.folder);
            Ok(())
        }
        code => anyhow::bail!("Could not let {} add backups to {} (icacls {code}).", grant.account, grant.folder),
    }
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
}
