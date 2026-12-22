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
const EXECUTE: u32 = 0x20;
const LIST: u32 = 0x1;
const ADD_FILE: u32 = 0x2;
const ADD_FOLDER: u32 = 0x4;
const WRITE_EA: u32 = 0x10;
const READ_ATTRIBUTES: u32 = 0x80;
const WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;
const DELETE_CHILD: u32 = 0x40;
/// Change who may use it, or take it over.
const CHANGE_PERMISSIONS: u32 = 0x4_0000 | 0x8_0000;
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

/// Whether a path is spelled in a way Windows would quietly change (a control
/// character, or a part ending in a dot or a space, "." and ".." among them).
fn odd_spelling(path: &str) -> bool {
    path.chars().any(char::is_control)
        || path.trim_end_matches('\\').split('\\').any(|part| part.ends_with('.') || part.ends_with(' '))
}

/// Why a folder may not be used as a backup folder. `system` folders may not be
/// touched at all; `in_use` ones (the program and company folders) need more
/// rights than a backup folder gives.
fn refusal(folder: &str, system: &[String], in_use: &[String]) -> Option<String> {
    let folder = folder.trim_end_matches('\\');
    if drive_of(folder).is_none() || folder.len() <= 3 {
        return Some(format!("Choose a folder on this computer, not a whole drive ({folder})."));
    }
    if folder[2..].contains(':') || odd_spelling(folder) {
        return Some(format!("Type the folder's plain name ({folder})."));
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
    // Spaces around what was typed are dropped when it is saved.
    usable(&dir.trim().replace('/', "\\"), &system_folders(), &in_use).map(drop)
}

/// The folder to use for `folder`: where it really is, once it passed every
/// check. `system` and `in_use` are as for [`refusal`].
fn usable(folder: &str, system: &[String], in_use: &[String]) -> Result<String, String> {
    // What was typed first, so that nothing odd is even opened.
    if let Some(why) = refusal(folder, system, in_use) {
        return Err(why);
    }
    #[cfg(windows)]
    {
        let real = real_path(folder).map_err(|e| format!("{e:#}"))?;
        let resolve = |list: &[String]| -> Vec<String> {
            list.iter().map(|p| real_path(p).unwrap_or_else(|_| p.clone())).collect()
        };
        match refusal(&real, &resolve(system), &resolve(in_use)) {
            Some(why) => Err(why),
            None => Ok(real),
        }
    }
    #[cfg(not(windows))]
    Ok(folder.to_string())
}

/// [`crate::win::final_path`] for a folder that may not exist yet: the part that
/// does is resolved, the rest added. Its disk must keep permissions.
#[cfg(windows)]
fn real_path(folder: &str) -> anyhow::Result<String> {
    let mut there = std::path::PathBuf::from(folder.trim_end_matches('\\'));
    if there.as_os_str().len() == 2 {
        there = format!("{folder}\\").into();
    }
    let mut rest = Vec::new();
    while std::fs::symlink_metadata(&there).is_err() {
        let Some(name) = there.file_name().map(ToOwned::to_owned) else {
            anyhow::bail!("There is no drive for {folder} on this computer.");
        };
        rest.push(name);
        there.pop();
    }
    let mut real = std::path::PathBuf::from(crate::win::final_path(&there)?);
    crate::win::needs_permission_disk(&real)?;
    real.extend(rest.into_iter().rev());
    Ok(real.to_string_lossy().trim_end_matches('\\').to_string())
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
    /// Other groups with a writer in them, as named in the list, each with the
    /// keepers who are members.
    shared: Vec<(String, Vec<String>)>,
}

/// Entries the portal makes itself: Administrators, SYSTEM, whoever made a file
/// (and their main group), and what an owner may do.
const OWN: [&str; 5] = ["BA", "SY", "CO", "CG", "OW"];

/// The permission list of a backup folder, worked out from the one it had.
///
/// An entry for a group a writer is in (the four broad ones, or any other) is
/// not kept: its rights go to the keepers in that group one by one.
fn closed(original: &Acl, who: &Who) -> Acl {
    let is = |list: &[String], sid: &str| list.iter().any(|s| s == sid);
    let members = |sid: &str| -> Option<&[String]> {
        if BROAD.contains(&sid) {
            return Some(&who.keepers);
        }
        who.shared.iter().find(|(group, _)| group == sid).map(|(_, keepers)| keepers.as_slice())
    };
    let (mut refusals, mut allows) = (Vec::new(), Vec::new());
    for entry in &original.aces {
        let sid = entry.sid();
        let deny = entry.kind.ends_with('D');
        let list = if deny { &mut refusals } else { &mut allows };
        if let Some(keepers) = members(sid) {
            for keeper in keepers {
                list.push(Ace { rest: entry.rest.replacen(sid, keeper, 1), ..entry.own() });
            }
        } else if !OWN.contains(&sid)
            && !is(&who.admins, sid)
            && (deny || !(is(&who.writers, sid) || is(&who.shut_out, sid)))
        {
            // Nobody may keep a refusal against an administrator (dropped above).
            list.push(entry.own());
        }
    }
    // Refusals come first, as Windows expects.
    let mut aces = refusals;
    for sid in ["BA", "SY"].into_iter().chain(who.admins.iter().map(String::as_str)) {
        aces.push(Ace::allow("OICI", "FA", sid));
    }
    // Without this, whoever made a file could give themselves the right to read it.
    aces.push(Ace::allow("OICI", hex(READ_ATTRIBUTES | SYNCHRONIZE), "OW"));
    for ace in allows {
        if !aces.contains(&ace) {
            aces.push(ace);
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

/// The permission list a new file made by `owner` in this folder gets.
fn new_file(folder: &Acl, owner: &str) -> Acl {
    let aces = folder
        .aces
        .iter()
        .filter(|a| a.flags.contains("OI"))
        .map(|a| {
            let rest = if a.sid() == "CO" { a.rest.replacen("CO", owner, 1) } else { a.rest.clone() };
            Ace { flags: String::new(), rest, ..a.clone() }
        })
        .collect();
    Acl { protected: true, aces }
}

/// The permission list of the folder itself: without what only passes down.
fn itself(folder: &Acl) -> Acl {
    let aces = folder.aces.iter().filter(|a| !a.flags.contains("IO")).map(|a| Ace { flags: String::new(), ..a.clone() }).collect();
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

/// An entry's rights as a number: Windows writes them as one, or as names.
fn mask(rights: &str) -> u32 {
    if let Some(number) = rights.strip_prefix("0x") {
        return u32::from_str_radix(number, 16).unwrap_or(0);
    }
    let named = |name: &[u8]| match name {
        b"CC" => 0x1, b"DC" => 0x2, b"LC" => 0x4, b"SW" => 0x8, b"RP" => 0x10, b"WP" => 0x20,
        b"DT" => 0x40, b"LO" => 0x80, b"CR" => 0x100, b"SD" => 0x1_0000, b"RC" => 0x2_0000,
        b"WD" => 0x4_0000, b"WO" => 0x8_0000, b"FA" => 0x1F_01FF, b"FR" => 0x12_0089,
        b"FW" => 0x12_0116, b"FX" => 0x12_00A0, b"GA" => 0x1000_0000, b"GX" => 0x2000_0000,
        b"GW" => 0x4000_0000, b"GR" => 0x8000_0000, _ => 0,
    };
    rights.as_bytes().chunks(2).fold(0, |all, name| all | named(name))
}

/// What a writer is refused on a file of someone else: reading it, running it
/// (which maps it to memory), and changing who may. Writing is left, so nothing
/// Miracle does there fails for this.
const REFUSED: u32 = LIST | EXECUTE | CHANGE_PERMISSIONS;

/// The same entry but for where it came from.
fn alike(a: &Ace, b: &Ace) -> bool {
    a.kind == b.kind && a.sid() == b.sid() && mask(&a.rights) == mask(&b.rights)
}

/// A file's kept list without what [`guarded`] added to it: every entry it had
/// stays.
fn unguarded(now: &Acl, original: &Acl) -> Acl {
    let added = |a: &Ace| {
        a.flags.is_empty()
            && (a.kind == "D" && mask(&a.rights) == REFUSED
                || a.kind == "A" && a.sid() == "OW" && mask(&a.rights) == READ_CONTROL)
    };
    let aces = now.aces.iter().map(Ace::own).filter(|a| !added(a) || original.aces.iter().any(|o| alike(o, a))).collect();
    Acl { protected: now.protected, aces }
}

/// The list kept on a file of someone else that is linked into the folder: what
/// it has, held by the file itself so nothing a folder passes down changes it,
/// and a refusal for each account with a Miracle app. Nobody else gains or
/// loses anything. An owner may always change the list unless an entry says
/// what an owner may do, so a writer who owns the file gets one.
fn guarded(now: &Acl, original: &Acl, writers: &[String], owner: &str) -> Acl {
    let mut aces: Vec<Ace> = writers
        .iter()
        .map(|sid| Ace { kind: "D".into(), ..Ace::allow("", hex(REFUSED), sid) })
        .collect();
    aces.extend(unguarded(now, original).aces);
    if writers.iter().any(|w| w == owner) && !aces.iter().any(|a| a.sid() == "OW") {
        aces.push(Ace::allow("", hex(READ_CONTROL), "OW"));
    }
    Acl { protected: true, aces }
}

/// Whether this list lets one of the writers read the file, now or after
/// changing the list.
#[cfg(windows)]
fn lets_read(original: &Acl, writers: &[String], owner: &str) -> anyhow::Result<bool> {
    // Groups that come with signing in, which the check below doesn't know of.
    const SIGNED_IN: [&str; 5] = ["IU", "S-1-5-4", "S-1-5-14", "S-1-2-0", "S-1-2-1"];
    const READS: u32 = LIST | CHANGE_PERMISSIONS | 0x9000_0000; // generic read, all
    if original.aces.iter().any(|a| a.kind == "A" && SIGNED_IN.contains(&a.sid()) && mask(&a.rights) & READS != 0) {
        return Ok(true);
    }
    let list = pinned(original).text();
    for writer in writers {
        if crate::win::effective_rights(writer, owner, &list)? & (LIST | CHANGE_PERMISSIONS) != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What could not be checked in each folder, at its last check.
type Passed = std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;
static PASSED_OVER: std::sync::Mutex<Passed> = std::sync::Mutex::new(Passed::new());

#[cfg_attr(not(windows), allow(dead_code))]
fn passed_over(folder: &str, path: &str, why: &str) {
    tracing::warn!("could not check {path}: {why}");
    PASSED_OVER.lock().unwrap().entry(folder.to_string()).or_default().insert(path.to_string());
}

/// What the portal warns an administrator about, when there is anything.
pub async fn warning(pool: &sqlx::SqlitePool) -> Option<String> {
    let linked = crate::db::backup_kept_paths(pool).await.unwrap_or_default();
    let passed: Vec<String> = PASSED_OVER.lock().unwrap().values().flatten().cloned().collect();
    warning_text(&linked, &passed)
}

fn warning_text(linked: &[String], passed: &[String]) -> Option<String> {
    let first = |paths: &[String]| {
        let more = match paths.len() {
            0 | 1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        paths.first().map(|p| format!("{p}{more}"))
    };
    let parts: Vec<String> = [
        first(linked).map(|p| format!("{p} also has another name outside the folder. Accounts with Miracle can't read it.")),
        first(passed).map(|p| format!("{p} couldn't be checked.")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Delete Miracle's test file from `folder` if it was left there.
fn remove_stale_probe(folder: &std::path::Path) -> std::io::Result<bool> {
    let probe = folder.join(PROBE);
    let stale = std::fs::symlink_metadata(&probe)
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .is_some_and(|t| t.elapsed().is_ok_and(|age| age >= PROBE_STALE));
    if stale {
        std::fs::remove_file(&probe)?;
    }
    Ok(stale)
}

/// Clear left-over test files from every backup folder the portal looks after.
#[cfg(windows)]
pub async fn sweep(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    for folder in db::backup_folders(pool).await? {
        match remove_stale_probe(std::path::Path::new(&folder.folder)) {
            Ok(true) => tracing::info!("removed a left-over Miracle test file from {}", folder.folder),
            Ok(false) => {}
            Err(e) => tracing::warn!("a left-over Miracle test file in {} can't be removed, so backups there fail: {e}", folder.folder),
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

/// A file or folder inside, whose own permissions the portal replaced.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Child {
    pub path: String,
    pub original: String,
    /// Which file it was, so that nothing else put under its name is changed.
    pub volume: i64,
    pub file: i64,
}

#[cfg(windows)]
impl Child {
    fn id(&self) -> (u32, u64) {
        (self.volume as u32, self.file as u64)
    }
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
    let restricted = restricted_accounts(&plan.others).await?;
    let mut errors = plan.errors.clone();
    for job in plan.jobs {
        if let Err(e) = run_job(pool, &job, &plan.others, &restricted, repair).await {
            errors.push(format!("{e:#}"));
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

/// Close one folder for its writers, or give it back when it has none.
#[cfg(windows)]
async fn run_job(
    pool: &sqlx::SqlitePool,
    job: &Job,
    others: &[(String, String)],
    restricted: &HashSet<String>,
    repair: bool,
) -> anyhow::Result<()> {
    let folder = job.folder.clone();
    if job.writers.is_empty() {
        let original = job.original.clone().unwrap_or_default();
        let children = db::backup_children(pool, &folder).await?;
        let kept = db::backup_kept(pool, &folder).await?;
        let path = folder.clone();
        tokio::task::spawn_blocking(move || {
            let _rights = rights();
            give_back(&path, &original, &children, &kept)
        })
        .await??;
        db::remove_backup_grants(pool, &folder).await?;
        db::remove_backup_folder(pool, &folder).await?;
        tracing::info!("gave the Miracle backup folder {folder} its permissions back");
        return Ok(());
    }
    let mut who = Who { writers: job.writers.iter().map(|g| g.sid.clone()).collect(), ..Who::default() };
    who.admins = host::admin_accounts();
    for (_, sid) in others {
        if who.writers.contains(sid) || who.admins.contains(sid) {
            continue;
        }
        match restricted.contains(sid) {
            true => who.shut_out.push(sid.clone()),
            false => who.keepers.push(sid.clone()),
        }
    }
    // Look first: a folder that can't be closed safely is left as it is.
    let (path, stored) = (folder.clone(), job.original.clone());
    PASSED_OVER.lock().unwrap().remove(&folder);
    let closing = tokio::task::spawn_blocking(move || {
        let _rights = rights();
        check(&path, stored, who, repair)
    })
    .await??;
    // What the folder had is stored before it is changed, once.
    if job.original.is_none() {
        db::add_backup_folder(pool, &folder, &closing.original).await?;
    }
    // Before anything is passed down: files of others that were linked in.
    let own = keep_strangers(pool, &folder, &closing.writers).await?;
    let (path, writers) = (folder.clone(), closing.writers.clone());
    let open = tokio::task::spawn_blocking(move || {
        let _rights = rights();
        write(&path, closing, &own)
    })
    .await??;
    for child in &open {
        db::add_backup_child(pool, &folder, child).await?;
    }
    let path = folder.clone();
    tokio::task::spawn_blocking(move || {
        let _rights = rights();
        shut(&path, &open, &writers)
    })
    .await??;
    db::remove_backup_grants(pool, &folder).await?;
    for grant in &job.writers {
        db::add_backup_grant(pool, grant).await?;
    }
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
                match usable(&folder, &system, &in_use) {
                    Err(why) => {
                        plan.errors.push(why);
                        unsure.insert(sid.clone());
                    }
                    Ok(folder) => {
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

/// The accounts (by SID) the portal restricts to one program: they can't use
/// Miracle outside it, so they need nothing the folder used to give everyone.
/// Read from the portal's own record; no account's settings file is opened.
#[cfg(windows)]
async fn restricted_accounts(accounts: &[(String, String)]) -> anyhow::Result<HashSet<String>> {
    let sids: Vec<String> = accounts.iter().map(|(_, sid)| sid.clone()).collect();
    Ok(tokio::task::spawn_blocking(move || sids.into_iter().filter(|sid| host::is_restricted(sid)).collect()).await?)
}

/// Read and change whatever is in a backup folder on this thread, however its
/// list is written (a list can shut out even SYSTEM).
#[cfg(windows)]
fn rights() -> Option<crate::win::BackupRestore> {
    crate::win::BackupRestore::begin().map_err(|e| tracing::warn!("{e:#}")).ok()
}

#[cfg(windows)]
fn read_acl(path: &std::path::Path) -> anyhow::Result<Acl> {
    Ok(Acl::parse(&crate::win::dacl_sddl(path)?))
}

/// The groups named in `original` that a writer is in, other than the broad
/// ones, each with the keepers in it.
#[cfg(windows)]
fn shared_groups(original: &Acl, who: &Who) -> Vec<(String, Vec<String>)> {
    // Who is in these depends on how someone signed in, not on a list of
    // members: a writer may be, and so may a keeper.
    const BY_SIGN_IN: [&str; 14] = [
        "S-1-1-0", "S-1-2-0", "S-1-2-1", "S-1-5-2", "S-1-5-4", "S-1-5-11", "S-1-5-14", "S-1-5-15",
        "S-1-5-64-10", "S-1-5-64-14", "S-1-5-113", "S-1-5-114", "S-1-5-1000", "S-1-5-32-545",
    ];
    let mut shared: Vec<(String, Vec<String>)> = Vec::new();
    for entry in &original.aces {
        let sid = entry.sid();
        if BROAD.contains(&sid) || OWN.contains(&sid) || shared.iter().any(|(g, _)| g == sid) {
            continue;
        }
        let Ok(full) = crate::win::full_sid(sid) else { continue };
        if BY_SIGN_IN.contains(&full.as_str()) {
            shared.push((sid.to_string(), who.keepers.clone()));
            continue;
        }
        // Only a group of this computer can hold its accounts.
        let members = crate::win::name_of_sid(&full).and_then(|name| crate::win::group_members(&name));
        let Ok(Some(members)) = members else { continue };
        let inside = |account: &String| members.iter().any(|(m, _)| m == account);
        let everyone = members.iter().any(|(m, _)| BY_SIGN_IN.contains(&m.as_str()));
        if everyone || who.writers.iter().any(inside) {
            let keepers = who.keepers.iter().filter(|k| everyone || inside(k)).cloned().collect();
            shared.push((sid.to_string(), keepers));
        }
    }
    shared
}

/// Ask Windows what the finished list would really allow. An error when a
/// writer could open a backup or change who may, or an administrator would be
/// shut out.
#[cfg(windows)]
fn verify(next: &Acl, who: &Who) -> anyhow::Result<()> {
    const ALL: u32 = 0x1F_01FF;
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    let rights = |sid: &str, owner: &str, acl: &Acl| crate::win::effective_rights(sid, owner, &acl.text());
    let folder = itself(next);
    for writer in &who.writers {
        let own = rights(writer, writer, &new_file(next, writer))?;
        let other = rights(writer, ADMINISTRATORS, &new_file(next, ADMINISTRATORS))?;
        let inside = rights(writer, ADMINISTRATORS, &folder)?;
        if own & (LIST | CHANGE_PERMISSIONS) != 0
            || other & (LIST | CHANGE_PERMISSIONS | DELETE) != 0
            || inside & (DELETE_CHILD | CHANGE_PERMISSIONS) != 0
        {
            anyhow::bail!(
                "An account with a Miracle app would still be able to open the backups through a group it is in, \
                 so the folder was left as it was."
            );
        }
    }
    for admin in &who.admins {
        if rights(admin, ADMINISTRATORS, &folder)? & ALL != ALL
            || rights(admin, ADMINISTRATORS, &new_file(next, ADMINISTRATORS))? & ALL != ALL
        {
            anyhow::bail!("An administrator would lose access through a group, so the folder was left as it was.");
        }
    }
    Ok(())
}

/// Everything inside `folder` as (path, is a folder), without going through
/// links: Windows does not pass rights down through them either. What cannot
/// be looked into is named in the log and passed over.
#[cfg(windows)]
fn inside(folder: &std::path::Path) -> anyhow::Result<Vec<(std::path::PathBuf, bool)>> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    let (mut found, mut todo) = (Vec::new(), vec![folder.to_path_buf()]);
    while let Some(dir) = todo.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if dir == folder => anyhow::bail!("Could not look into {}: {e}", dir.display()),
            Err(e) => {
                passed_over(&folder.to_string_lossy(), &dir.to_string_lossy(), &e.to_string());
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Miracle's test file comes and goes.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.file_attributes() & REPARSE_POINT != 0 {
                tracing::warn!("{} is a link; what it points at is left alone", path.display());
                continue;
            }
            if meta.is_dir() {
                todo.push(path.clone());
            }
            found.push((path, meta.is_dir()));
        }
    }
    Ok(found)
}

/// The first name a file has outside `folder`; an error when its names can't
/// all be listed.
#[cfg(windows)]
fn name_outside(file: &std::path::Path, folder: &str) -> anyhow::Result<Option<String>> {
    Ok(crate::win::file_names(file)?.into_iter().find(|name| !within(name, folder)))
}

/// A file as the database names it.
#[cfg(windows)]
fn key((volume, file): (u32, u64)) -> (i64, i64) {
    (i64::from(volume), file as i64)
}

/// The files in a folder by how many names they have.
#[cfg(windows)]
#[derive(Default)]
struct Survey {
    single: Vec<(i64, i64)>,
    several: Vec<(std::path::PathBuf, (u32, u64))>,
}

#[cfg(windows)]
fn survey(folder: &str) -> anyhow::Result<Survey> {
    let mut survey = Survey::default();
    for (path, is_dir) in inside(std::path::Path::new(folder))? {
        if is_dir {
            continue;
        }
        match crate::win::file_info(&path) {
            Ok((id, 1)) => survey.single.push(key(id)),
            Ok((id, _)) => survey.several.push((path, id)),
            Err(e) if path.exists() => passed_over(folder, &path.to_string_lossy(), &format!("{e:#}")),
            Err(_) => {}
        }
    }
    Ok(survey)
}

/// The same entries held by the file itself: the same access, and nothing a
/// folder passes down changes it.
fn pinned(acl: &Acl) -> Acl {
    Acl { protected: true, aces: acl.aces.iter().map(Ace::own).collect() }
}

/// A file has one set of permissions under all its names. One that was not made
/// in the folder and has a name outside it belongs to someone else: before the
/// folder's permissions can reach it, the ones it has are put on the file
/// itself. Gives the files known to be backups.
#[cfg(windows)]
async fn keep_strangers(pool: &sqlx::SqlitePool, folder: &str, writers: &[String]) -> anyhow::Result<HashSet<(i64, i64)>> {
    let path = folder.to_string();
    let found = tokio::task::spawn_blocking(move || {
        let _rights = rights();
        survey(&path)
    })
    .await??;
    db::add_backup_own(pool, folder, &found.single).await?;
    let own = db::backup_own(pool, folder).await?;
    let kept = db::backup_kept(pool, folder).await?;
    let (path, known, made) = (folder.to_string(), kept.clone(), own.clone());
    let strangers = tokio::task::spawn_blocking(move || {
        let _rights = rights();
        strangers(&path, found.several, &known, &made)
    })
    .await??;
    // What each had is stored before it is changed.
    for child in &strangers {
        db::add_backup_kept(pool, folder, child).await?;
    }
    let (path, writers) = (folder.to_string(), writers.to_vec());
    let (gone, moved) = tokio::task::spawn_blocking(move || {
        let _rights = rights();
        pin_strangers(&path, &strangers, &kept, &writers)
    })
    .await??;
    for child in &moved {
        db::add_backup_kept(pool, folder, child).await?;
    }
    for (volume, file) in gone {
        db::remove_backup_kept(pool, volume, file).await?;
    }
    Ok(own)
}

/// The files with several names that are someone else's, each with the
/// permissions it had.
#[cfg(windows)]
fn strangers(
    folder: &str,
    several: Vec<(std::path::PathBuf, (u32, u64))>,
    kept: &[Child],
    own: &HashSet<(i64, i64)>,
) -> anyhow::Result<Vec<Child>> {
    let mut found = Vec::new();
    for (path, id) in several {
        let record = kept.iter().find(|k| k.id() == id);
        if record.is_none() && (own.contains(&key(id)) || matches!(name_outside(&path, folder), Ok(None))) {
            continue;
        }
        let original = match record {
            Some(k) => k.original.clone(),
            None => match crate::win::hold(&path, id).and_then(|h| h.map(|h| h.dacl_sddl()).transpose()) {
                Ok(Some(original)) => original,
                Ok(None) => continue,
                Err(e) => {
                    passed_over(folder, &path.to_string_lossy(), &format!("{e:#}"));
                    continue;
                }
            },
        };
        let (volume, file) = key(id);
        found.push(Child { path: path.to_string_lossy().into_owned(), original, volume, file });
    }
    Ok(found)
}

/// Put each stranger's permissions on the file itself, with a refusal for the
/// writers. Gives the records no longer needed, and the ones still needed for a
/// file that the survey didn't find, under the path it has now.
#[cfg(windows)]
fn pin_strangers(
    folder: &str,
    strangers: &[Child],
    kept: &[Child],
    writers: &[String],
) -> anyhow::Result<(Vec<(i64, i64)>, Vec<Child>)> {
    for child in strangers {
        let path = std::path::Path::new(&child.path);
        let Some(held) = held(path, child, folder) else { continue };
        if refuse(&held, child, writers, &crate::win::owner_sid(path)?)? {
            tracing::warn!("{} also has a name outside the backup folder; accounts with Miracle can't read it", child.path);
        }
    }
    // The others on record: one of their names, or the one here, has gone.
    let volume = std::path::PathBuf::from(format!("{}\\", drive_of(folder).unwrap_or_default()));
    let (mut gone, mut moved) = (Vec::new(), Vec::new());
    for child in kept.iter().filter(|k| !strangers.iter().any(|s| s.id() == k.id())) {
        let Some(held) = crate::win::hold_id(&volume, child.id())? else {
            gone.push((child.volume, child.file));
            continue;
        };
        let (_, names) = held.info()?;
        let path = held.path()?;
        if names == 1 && within(&path, folder) {
            // Only the folder's now: it takes the folder's permissions.
            held.set_dacl("D:", false)?;
        } else {
            // It may hold a backup written since, so a list that lets a writer
            // read is not given back while the folder is closed.
            let owner = crate::win::owner_sid(std::path::Path::new(&path))?;
            if lets_read(&Acl::parse(&child.original), writers, &owner)? {
                refuse(&held, child, writers, &owner)?;
                moved.push(Child { path, ..child.clone() });
                continue;
            }
            give_original(&held, child)?;
        }
        gone.push((child.volume, child.file));
    }
    Ok((gone, moved))
}

/// Refuse today's writers on a file of someone else; whether that changed it.
#[cfg(windows)]
fn refuse(held: &crate::win::Held, child: &Child, writers: &[String], owner: &str) -> anyhow::Result<bool> {
    let now = held.dacl_sddl()?;
    let next = guarded(&Acl::parse(&now), &Acl::parse(&child.original), writers, owner);
    let change = crate::win::sddl_aces(&next.text())? != crate::win::sddl_aces(&now)?;
    if change {
        held.store_dacl(&next.text())?;
    }
    Ok(change)
}

/// The very list a file had, unless somebody changed it since.
#[cfg(windows)]
fn give_original(held: &crate::win::Held, child: &Child) -> anyhow::Result<()> {
    let original = Acl::parse(&child.original);
    let now = unguarded(&Acl::parse(&held.dacl_sddl()?), &original);
    if now.text() == pinned(&original).text() {
        held.store_dacl(&child.original)?;
    }
    Ok(())
}

/// A checked plan for one folder.
#[cfg(windows)]
struct Closing {
    original: String,
    writers: Vec<String>,
    /// The list to set; `None` when the folder already has it.
    next: Option<Acl>,
    /// The folder is held open from here until it is closed.
    _pin: crate::win::PinnedFolder,
}

/// Work out what closing `folder` would do, changing nothing (a missing folder
/// is made).
#[cfg(windows)]
fn check(folder: &str, stored: Option<String>, mut who: Who, repair: bool) -> anyhow::Result<Closing> {
    let path = std::path::Path::new(folder);
    std::fs::create_dir_all(path).map_err(|e| anyhow::anyhow!("Could not make the folder {folder}: {e}"))?;
    let pin = crate::win::pin_folder(path)?;
    // A link put on the way since the folder was checked would lead elsewhere.
    if !crate::win::final_path(path)?.eq_ignore_ascii_case(folder) {
        anyhow::bail!("{folder} now leads to another folder, so its permissions were left alone.");
    }
    crate::win::needs_permission_disk(path)?;
    let now = read_acl(path)?;
    let original = match stored {
        Some(original) => original,
        None if now.locked_by_us() => {
            tracing::warn!(
                "{folder} was closed before and what it had is not on record: people who use this computer \
                 get no access until the folder is given back"
            );
            String::new()
        }
        None => now.text(),
    };
    let mut had = if original.is_empty() { Acl::default() } else { Acl::parse(&original) };
    // Some accounts are written by a short name ("LA"): compare them in full.
    for ace in &mut had.aces {
        let sid = ace.sid().to_string();
        if !sid.starts_with("S-1-") && !BROAD.contains(&sid.as_str()) && !OWN.contains(&sid.as_str()) {
            if let Ok(full) = crate::win::full_sid(&sid) {
                if who.admins.contains(&full) {
                    ace.rest = ace.rest.replacen(&sid, &full, 1);
                }
            }
        }
    }
    who.shared = shared_groups(&had, &who);
    let next = closed(&had, &who);
    verify(&next, &who)?;
    let same = !repair && crate::win::sddl_aces(&next.text())? == crate::win::sddl_aces(&now.text())?;
    Ok(Closing { original, writers: who.writers, next: (!same).then_some(next), _pin: pin })
}

/// Set the folder's list (when it needs it), then find what inside still lets a
/// writer in, with what it has now: by permissions of its own, or, for a file
/// with a second name, by what the folder of that name passed to it. So this
/// runs at every check. A file with a name outside is only changed when it is
/// a backup made here (`own`).
///
/// Windows passes the folder's list down by itself, so a second name given to
/// someone's file after [`keep_strangers`] looked and before this is done is
/// not held back.
#[cfg(windows)]
fn write(folder: &str, closing: Closing, own: &HashSet<(i64, i64)>) -> anyhow::Result<Vec<Child>> {
    let path = std::path::Path::new(folder);
    if let Some(next) = &closing.next {
        crate::win::set_dacl(path, &next.text(), next.protected)?;
        tracing::info!("set the permissions of the Miracle backup folder {folder}");
    }
    let mut open = Vec::new();
    for (child, is_dir) in inside(path)? {
        match still_open(&child, is_dir, folder, &closing.writers, own) {
            Ok(Some(found)) => open.push(found),
            Ok(None) => {}
            // Whoever made a file can shut even the portal out of it: the rest
            // of the folder is still looked at.
            Err(e) if child.exists() => passed_over(folder, &child.to_string_lossy(), &format!("{e:#}")),
            Err(_) => {}
        }
    }
    Ok(open)
}

#[cfg(windows)]
fn still_open(
    child: &std::path::Path,
    is_dir: bool,
    folder: &str,
    writers: &[String],
    own: &HashSet<(i64, i64)>,
) -> anyhow::Result<Option<Child>> {
    // Which file this is, before its permissions are read.
    let (id, names) = crate::win::file_info(child)?;
    let several = !is_dir && names > 1;
    if several && !own.contains(&key(id)) && !matches!(name_outside(child, folder), Ok(None)) {
        return Ok(None);
    }
    let acl = read_acl(child)?;
    let its_own = acl.protected || several || acl.aces.iter().any(|a| !a.inherited());
    if !its_own || !lets_in(child, is_dir, &acl, writers)? {
        return Ok(None);
    }
    let (volume, file) = key(id);
    Ok(Some(Child { path: child.to_string_lossy().into_owned(), original: acl.text(), volume, file }))
}

/// Whether a writer could read a file, or change who may use a file or folder.
/// A folder also counts by what it passes on: files made in it later get that.
#[cfg(windows)]
fn lets_in(path: &std::path::Path, is_dir: bool, acl: &Acl, writers: &[String]) -> anyhow::Result<bool> {
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    let owner = crate::win::owner_sid(path)?;
    // On a folder the "read" bit only lists names.
    let bad = CHANGE_PERMISSIONS | if is_dir { DELETE_CHILD } else { LIST };
    let rights = |sid: &str, owner: &str, acl: &Acl| crate::win::effective_rights(sid, owner, &acl.text());
    for writer in writers {
        if rights(writer, &owner, acl)? & bad != 0 {
            return Ok(true);
        }
        if is_dir
            && (rights(writer, writer, &new_file(acl, writer))? & (LIST | CHANGE_PERMISSIONS) != 0
                || rights(writer, ADMINISTRATORS, &new_file(acl, ADMINISTRATORS))? & (LIST | CHANGE_PERMISSIONS | DELETE) != 0)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Give what is inside and still open only the folder's permissions.
#[cfg(windows)]
fn shut(folder: &str, open: &[Child], writers: &[String]) -> anyhow::Result<()> {
    // Folders before what is in them: their change passes down.
    let mut sorted: Vec<&Child> = open.iter().collect();
    sorted.sort_by_key(|c| c.path.len());
    for child in sorted {
        let path = std::path::Path::new(&child.path);
        // Gone, or something else under its name: the next check looks at that.
        let Some(held) = held(path, child, folder) else { continue };
        held.set_dacl("D:", false)?;
        if lets_in(path, path.is_dir(), &read_acl(path)?, writers)? {
            anyhow::bail!("An account with a Miracle app can still open {}.", child.path);
        }
        tracing::info!("{} had permissions of its own that let a Miracle account in; replaced", child.path);
    }
    Ok(())
}

/// The recorded file or folder, held open; `None` (and a note) when it is not
/// there. A folder on the way swapped for a link leads elsewhere, ID and all, so
/// what is held must still be inside `folder`.
#[cfg(windows)]
fn held(path: &std::path::Path, child: &Child, folder: &str) -> Option<crate::win::Held> {
    match crate::win::hold(path, child.id()) {
        Ok(Some(held)) if held.path().is_ok_and(|p| within(&p, folder)) => Some(held),
        Ok(Some(_)) => {
            tracing::warn!("{} now leads outside the backup folder; left alone", child.path);
            None
        }
        Ok(None) => {
            tracing::warn!("{} is no longer the file it was; left alone", child.path);
            None
        }
        Err(e) => {
            tracing::warn!("{} was left alone: {e:#}", child.path);
            None
        }
    }
}

/// Put a folder, and what was changed inside it, back as they were.
#[cfg(windows)]
fn give_back(folder: &str, original: &str, children: &[Child], kept: &[Child]) -> anyhow::Result<()> {
    // Files of others first: they are reached by number, folder or no folder.
    let volume = std::path::PathBuf::from(format!("{}\\", drive_of(folder).unwrap_or_default()));
    let path = std::path::Path::new(folder);
    if !path.exists() {
        for child in kept {
            if let Some(held) = crate::win::hold_id(&volume, child.id())? {
                give_original(&held, child)?;
            }
        }
        return Ok(()); // nothing else left to give back
    }
    let _pin = crate::win::pin_folder(path)?;
    let original = if original.is_empty() { Acl::default() } else { Acl::parse(original) };
    let back = restored(&original);
    crate::win::set_dacl(path, &back.text(), back.protected)?;
    // What is deepest first: a folder's own list may shut out even the portal
    // from looking at what is in it.
    let mut deepest: Vec<&Child> = children.iter().collect();
    deepest.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
    for child in deepest {
        let path = std::path::Path::new(&child.path);
        let Some(held) = held(path, child, folder) else { continue };
        // What it had may let someone in, so not for a file that can also be
        // reached from outside.
        let several = !path.is_dir() && held.info()?.1 > 1;
        if several && !matches!(name_outside(path, folder), Ok(None)) {
            tracing::warn!("{} has a name outside the folder, or its names can't be listed; left closed", child.path);
            continue;
        }
        let back = restored(&Acl::parse(&child.original));
        held.set_dacl(&back.text(), back.protected)?;
    }
    for child in kept {
        if let Some(held) = crate::win::hold_id(&volume, child.id())? {
            give_original(&held, child)?;
        }
    }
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
            shared: Vec::new(),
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
    fn a_group_with_a_writer_in_it_is_split_into_its_keepers() {
        let original = Acl::parse("D:(A;OICI;0x1200a9;;;RD)(A;OICI;FA;;;S-1-5-32-547)(A;OICIIO;GA;;;CG)");
        let mut who = who();
        who.shared = vec![("RD".into(), vec!["S-1-5-21-1-2-3-1002".into()])];
        let next = closed(&original, &who);
        assert!(of(&next, "RD").is_empty() && of(&next, "CG").is_empty());
        assert_eq!(of(&next, "S-1-5-21-1-2-3-1002"), [&Ace::allow("OICI", "0x1200a9", "S-1-5-21-1-2-3-1002")]);
        // A group without writers keeps its entry.
        assert_eq!(of(&next, "S-1-5-32-547").len(), 1);
    }

    #[test]
    fn no_refusal_survives_against_an_administrator() {
        let original = Acl::parse(
            "D:(D;OICI;FA;;;BA)(D;OICI;FA;;;SY)(D;OICI;FA;;;S-1-5-21-1-2-3-500)(D;OICI;SD;;;WD)(D;OICI;FA;;;S-1-5-21-9)",
        );
        let next = closed(&original, &who());
        let denied: Vec<&str> = next.aces.iter().filter(|a| a.kind == "D").map(Ace::sid).collect();
        // Against everyone: only the people who use the computer themselves.
        assert_eq!(denied, ["S-1-5-21-1-2-3-1002", "S-1-5-21-9"]);
        // Given back, they are all there again.
        assert_eq!(restored(&original).aces, original.aces);
    }

    #[test]
    fn what_a_new_file_and_the_folder_get() {
        let next = closed(&Acl::parse(INHERITED), &who());
        let writer = "S-1-5-21-1-2-3-1001";
        let file = new_file(&next, writer);
        assert_eq!(
            of(&file, writer).iter().map(|a| &*a.rights).collect::<Vec<_>>(),
            ["0x10000", "0x120116"]
        );
        assert_eq!(of(&itself(&next), writer).iter().map(|a| &*a.rights).collect::<Vec<_>>(), ["0x100007"]);
    }

    #[test]
    fn other_spellings_of_a_path_are_refused() {
        let system = vec![r"C:\Windows".to_string()];
        for f in [r"C:\.", r"C:\.\Windows", r"C:\Windows.", r"C:\Windows ", "C:\\Back\nups", r"C:\x\..\Windows", r"C:\. \x"] {
            assert!(refusal(f, &system, &[]).is_some(), "{f:?}");
        }
        assert!(refusal(r"C:\Back.ups\MIR90 BACKUP", &system, &[]).is_none());
    }

    /// Real Windows: close a temporary folder for one account, ask Windows what
    /// it may do, and give the folder back.
    #[cfg(windows)]
    #[test]
    fn a_real_folder_closes_and_comes_back() {
        const WRITER: &str = "S-1-5-19"; // Local Service: an ordinary account
        let dir = std::env::temp_dir().join(format!("ap-close-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sun")).unwrap();
        std::fs::write(dir.join("Sun").join("cmp0001.zip"), "x").unwrap();
        // A day folder cut off from its parent, open to the account.
        std::fs::create_dir_all(dir.join("Mon")).unwrap();
        std::fs::write(dir.join("Mon").join("cmp0002.zip"), "x").unwrap();
        let cut_off = format!("D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;{WRITER})");
        crate::win::set_dacl(&dir.join("Mon"), &cut_off, true).unwrap();
        // A junction in a day folder: nothing may reach what it points at.
        let outside = std::env::temp_dir().join(format!("ap-outside-{}", std::process::id()));
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        std::fs::write(outside.join("deep").join("a.txt"), "x").unwrap();
        let link = dir.join("Sun").join("link");
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&outside).status();
        assert!(made.unwrap().success());
        // A backup with a second name outside the folder.
        std::fs::write(dir.join("Sun").join("cmp0003.zip"), "x").unwrap();
        let other_name = outside.join("copy.zip");
        std::fs::hard_link(dir.join("Sun").join("cmp0003.zip"), &other_name).unwrap();
        let elsewhere = || ["", "deep", r"deep\a.txt"].map(|p| crate::win::dacl_sddl(&outside.join(p)).unwrap());
        let untouched = elsewhere();
        let folder = crate::win::final_path(&dir).unwrap();
        let all = || {
            ["", "Sun", r"Sun\cmp0001.zip", "Mon", r"Mon\cmp0002.zip"].map(|p| crate::win::dacl_sddl(&dir.join(p)).unwrap())
        };
        let before = all();
        let who = Who { writers: vec![WRITER.into()], admins: host::admin_accounts(), ..Who::default() };
        let closing = check(&folder, None, who, true).unwrap();
        let original = closing.original.clone();
        // The second name is of a backup made here.
        let own: HashSet<(i64, i64)> = survey(&folder).unwrap().several.iter().map(|(_, id)| key(*id)).collect();
        let open = write(&folder, closing, &own).unwrap();
        shut(&folder, &open, &[WRITER.to_string()]).unwrap();
        assert_eq!(elsewhere(), untouched, "closing went through the junction");
        // Once more, as at every start.
        let who = Who { writers: vec![WRITER.into()], admins: host::admin_accounts(), ..Who::default() };
        let again = check(&folder, Some(original.clone()), who, true).unwrap();
        let more = write(&folder, again, &own).unwrap();
        shut(&folder, &more, &[WRITER.to_string()]).unwrap();
        assert_eq!(elsewhere(), untouched, "repair went through the junction");
        let can = |path: &std::path::Path| {
            let owner = crate::win::owner_sid(path).unwrap();
            crate::win::effective_rights(WRITER, &owner, &crate::win::dacl_sddl(path).unwrap()).unwrap()
        };
        assert_eq!(can(&other_name) & (LIST | CHANGE_PERMISSIONS | DELETE), 0, "the other name opens a backup");
        assert!(name_outside(&dir.join("Sun").join("cmp0003.zip"), &folder).unwrap().is_some());
        assert!(name_outside(&dir.join("Sun").join("cmp0001.zip"), &folder).unwrap().is_none());
        // Someone rewrites the permissions where the other name is: the usual
        // check (no repair) closes the backup again.
        crate::win::set_dacl(&outside, &format!("D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;{WRITER})"), true).unwrap();
        assert_ne!(can(&other_name) & LIST, 0, "Windows passes it on to the other name");
        let who = Who { writers: vec![WRITER.into()], admins: host::admin_accounts(), ..Who::default() };
        let usual = check(&folder, Some(original.clone()), who, false).unwrap();
        let found = write(&folder, usual, &own).unwrap();
        shut(&folder, &found, &[WRITER.to_string()]).unwrap();
        assert_eq!(can(&other_name) & (LIST | CHANGE_PERMISSIONS | DELETE), 0, "still open");
        for name in [r"Sun\cmp0001.zip", r"Mon\cmp0002.zip"] {
            let file = dir.join(name);
            let owner = crate::win::owner_sid(&file).unwrap();
            let can = crate::win::effective_rights(WRITER, &owner, &crate::win::dacl_sddl(&file).unwrap()).unwrap();
            assert_eq!(can & (LIST | CHANGE_PERMISSIONS | DELETE), 0, "{name}: {can:x}");
            assert_ne!(can & ADD_FILE, 0, "{name}: {can:x}");
        }
        let theirs = elsewhere();
        // Something else under a recorded name is not touched.
        let mut swapped = open.clone();
        for child in &mut swapped {
            child.file += 1;
        }
        let day = crate::win::dacl_sddl(&dir.join("Mon")).unwrap();
        shut(&folder, &swapped, &[WRITER.to_string()]).unwrap();
        assert_eq!(crate::win::dacl_sddl(&dir.join("Mon")).unwrap(), day);
        give_back(&folder, &original, &open, &[]).unwrap();
        assert_eq!(all(), before);
        assert_eq!(elsewhere()[1..], theirs[1..], "giving back went through the junction");
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// Real Windows: someone else's file linked into the folder keeps exactly
    /// the permissions it had, and a file that shuts the portal out does not
    /// stop the rest.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_linked_in_file_of_another_keeps_its_permissions() {
        const WRITER: &str = "S-1-5-19"; // Local Service
        const OTHER: &str = "S-1-5-20"; // Network Service
        crate::win::drop_backup_rights();
        let dir = std::env::temp_dir().join(format!("ap-strange-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("ap-theirs-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sun")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        crate::win::set_dacl(&outside, &format!("D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;{WRITER})(A;OICI;0x1200a9;;;{OTHER})"), true)
            .unwrap();
        let theirs = outside.join("theirs.dat");
        std::fs::write(&theirs, "x").unwrap();
        std::fs::write(dir.join("cmp0001.zip"), "x").unwrap();
        let hidden = dir.join("Sun").join("hidden.zip");
        std::fs::write(&hidden, "x").unwrap();
        // A day folder and a file that shut out SYSTEM, and this test too.
        std::fs::create_dir_all(dir.join("Mon")).unwrap();
        std::fs::write(dir.join("Mon").join("cmp0002.zip"), "x").unwrap();
        let shut_all = format!("D:P(A;OICI;FA;;;{WRITER})(A;OICI;0x80;;;OW)(D;OICI;FA;;;SY)");
        crate::win::set_dacl(&dir.join("Mon").join("cmp0002.zip"), &shut_all, true).unwrap();
        crate::win::set_dacl(&dir.join("Mon"), &shut_all, true).unwrap();
        crate::win::set_dacl(&hidden, &shut_all, true).unwrap();
        assert!(crate::win::dacl_sddl(&hidden).is_err(), "it really is shut");
        let shut_lists = || {
            let _rights = rights();
            [r"Sun\hidden.zip", "Mon", r"Mon\cmp0002.zip"].map(|p| crate::win::dacl_sddl(&dir.join(p)).unwrap())
        };
        let were = shut_lists();
        std::fs::hard_link(&theirs, dir.join("Sun").join("linked.dat")).unwrap();
        let had = crate::win::dacl_sddl(&theirs).unwrap();
        let rights = || {
            [WRITER, OTHER].map(|who| {
                let owner = crate::win::owner_sid(&theirs).unwrap();
                crate::win::effective_rights(who, &owner, &crate::win::dacl_sddl(&theirs).unwrap()).unwrap()
            })
        };
        // The writer loses reading and the list; everyone else nothing.
        let [writer, other] = rights();
        let expected = [writer & !REFUSED, other];

        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = crate::win::final_path(&dir).unwrap();
        let grant = Grant { account: "someone".into(), sid: WRITER.into(), folder: folder.clone() };
        let job = |original| Job { folder: folder.clone(), original, writers: vec![grant.clone()] };
        run_job(&pool, &job(None), &[], &HashSet::new(), true).await.unwrap();
        assert_eq!(rights(), expected, "after closing");
        let original = db::backup_folders(&pool).await.unwrap().remove(0).original;
        run_job(&pool, &job(Some(original.clone())), &[], &HashSet::new(), true).await.unwrap();
        assert_eq!(rights(), expected, "after a repair");
        run_job(&pool, &job(Some(original.clone())), &[], &HashSet::new(), false).await.unwrap();
        assert_eq!(rights(), expected, "after the five-minute check");
        assert!(warning(&pool).await.unwrap().contains("linked.dat"));
        let file = dir.join("cmp0001.zip");
        let owner = crate::win::owner_sid(&file).unwrap();
        let can = crate::win::effective_rights(WRITER, &owner, &crate::win::dacl_sddl(&file).unwrap()).unwrap();
        assert_eq!(can & (LIST | CHANGE_PERMISSIONS | DELETE), 0, "the backup beside it is closed: {can:x}");
        for name in [r"Sun\hidden.zip", r"Mon\cmp0002.zip"] {
            let file = dir.join(name);
            let owner = crate::win::owner_sid(&file).unwrap();
            let can = crate::win::effective_rights(WRITER, &owner, &crate::win::dacl_sddl(&file).unwrap()).unwrap();
            assert_eq!(can & (LIST | CHANGE_PERMISSIONS), 0, "{name} shut SYSTEM out and is closed: {can:x}");
        }
        assert!(!warning(&pool).await.unwrap().contains("couldn't be checked"));
        // Written over, then the name in the folder taken away: still refused,
        // because what it had lets this writer read.
        let linked = dir.join("Sun").join("linked.dat");
        let check = |writers: &[&str]| {
            let mut job = job(Some(original.clone()));
            job.writers = writers.iter().map(|sid| Grant { sid: sid.to_string(), ..grant.clone() }).collect();
            job
        };
        let back = Job { folder: folder.clone(), original: Some(original.clone()), writers: Vec::new() };
        for moved in [false, true] {
            std::fs::write(&linked, "newer").unwrap();
            match moved {
                false => std::fs::remove_file(&linked).unwrap(),
                true => std::fs::rename(&linked, outside.join("moved.dat")).unwrap(),
            }
            run_job(&pool, &check(&[WRITER]), &[], &HashSet::new(), false).await.unwrap();
            assert_eq!(rights(), expected, "name here gone, moved: {moved}");
            let text = warning(&pool).await.unwrap();
            assert!(!text.contains("linked.dat") && text.contains("ap-theirs-"), "{text}");
            // An account that gets Miracle is refused too; one that loses it is not.
            run_job(&pool, &check(&[WRITER, OTHER]), &[], &HashSet::new(), false).await.unwrap();
            assert_eq!(rights(), [writer & !REFUSED, other & !REFUSED], "both have Miracle");
            run_job(&pool, &check(&[OTHER]), &[], &HashSet::new(), false).await.unwrap();
            assert_eq!(rights(), [writer, other & !REFUSED], "only the other has Miracle");
            run_job(&pool, &check(&[WRITER]), &[], &HashSet::new(), false).await.unwrap();
            assert_eq!(rights(), expected, "back to one");
            run_job(&pool, &back, &[], &HashSet::new(), true).await.unwrap();
            assert_eq!(crate::win::dacl_sddl(&theirs).unwrap(), had, "after giving back, moved: {moved}");
            assert!(warning(&pool).await.is_none());
            std::fs::hard_link(&theirs, &linked).unwrap();
            run_job(&pool, &job(None), &[], &HashSet::new(), true).await.unwrap();
            assert_eq!(rights(), expected, "closed again");
        }
        // A file the writer can't read by its own list gets exactly that back.
        let private = outside.join("private.dat");
        std::fs::write(&private, "x").unwrap();
        crate::win::set_dacl(&private, &format!("D:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;0x1200a9;;;{OTHER})"), true).unwrap();
        let private_had = crate::win::dacl_sddl(&private).unwrap();
        std::fs::hard_link(&private, dir.join("private.dat")).unwrap();
        run_job(&pool, &check(&[WRITER]), &[], &HashSet::new(), false).await.unwrap();
        assert_ne!(crate::win::dacl_sddl(&private).unwrap(), private_had);
        std::fs::remove_file(dir.join("private.dat")).unwrap();
        run_job(&pool, &check(&[WRITER]), &[], &HashSet::new(), false).await.unwrap();
        assert_eq!(crate::win::dacl_sddl(&private).unwrap(), private_had, "nothing to read with it");
        assert!(!warning(&pool).await.unwrap().contains("private.dat"));
        // A day folder swapped for a link: the recorded file is elsewhere now.
        let thu = dir.join("Thu");
        let linked_dir = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&thu).arg(&outside).output().unwrap();
        assert!(linked_dir.status.success());
        let (id, _) = crate::win::file_info(&private).unwrap();
        let (volume, file) = key(id);
        let path = thu.join("private.dat").to_string_lossy().into_owned();
        shut(&folder, &[Child { path, original: "D:".into(), volume, file }], &[WRITER.to_string()]).unwrap();
        assert_eq!(crate::win::dacl_sddl(&private).unwrap(), private_had, "shut went through the link");
        std::fs::remove_dir(&thu).unwrap();

        run_job(&pool, &back, &[], &HashSet::new(), true).await.unwrap();
        assert_eq!(crate::win::dacl_sddl(&theirs).unwrap(), had, "after giving back");
        assert!(warning(&pool).await.is_none());
        assert_eq!(shut_lists(), were, "they have their own lists again");
        {
            let _rights = super::rights();
            for name in [r"Sun\hidden.zip", "Mon", r"Mon\cmp0002.zip"] {
                let (id, _) = crate::win::file_info(&dir.join(name)).unwrap();
                crate::win::hold(&dir.join(name), id).unwrap().unwrap().set_dacl("D:", false).unwrap();
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn rights_written_as_names_are_the_same_numbers() {
        assert_eq!(mask("CCWPWDWO"), REFUSED);
        assert_eq!(mask("0xc0021"), REFUSED);
        assert_eq!(mask("RC"), READ_CONTROL);
        assert_eq!(mask("FA"), 0x1F_01FF);
    }

    #[test]
    fn a_linked_file_only_refuses_the_writers() {
        let w = "S-1-5-21-1-2-3-1001".to_string();
        let original = Acl::parse("D:AI(A;ID;FA;;;BA)(A;ID;0x1301bf;;;BU)(D;;CC;;;S-1-5-21-9)");
        let owned = guarded(&original, &original, std::slice::from_ref(&w), &w);
        assert_eq!(
            owned.text(),
            format!("D:P(D;;0xc0021;;;{w})(A;;FA;;;BA)(A;;0x1301bf;;;BU)(D;;CC;;;S-1-5-21-9)(A;;0x20000;;;OW)")
        );
        // Done again it is the same, and taken off again it is what was there.
        assert_eq!(guarded(&owned, &original, std::slice::from_ref(&w), &w), owned);
        assert_eq!(unguarded(&owned, &original), pinned(&original));
        // Someone else's file: its owner keeps what an owner has.
        let theirs = guarded(&original, &original, std::slice::from_ref(&w), "S-1-5-21-9");
        assert!(!theirs.aces.iter().any(|a| a.sid() == "OW"));
        // No writers left: the refusal goes.
        assert_eq!(guarded(&theirs, &original, &[], "S-1-5-21-9"), pinned(&original));
    }

    #[test]
    fn the_warning_names_what_it_is_about() {
        assert_eq!(warning_text(&[], &[]), None);
        assert_eq!(
            warning_text(&["a".into(), "b".into()], &["c".into()]).unwrap(),
            "a (and 1 more) also has another name outside the folder. Accounts with Miracle can't read it. c couldn't be checked."
        );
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
        assert!(!remove_stale_probe(&dir).unwrap(), "one being used stays");
        let old = std::time::SystemTime::now() - PROBE_STALE * 2;
        std::fs::File::options().write(true).open(&probe).unwrap().set_modified(old).unwrap();
        assert!(remove_stale_probe(&dir).unwrap());
        assert!(!probe.exists() && dir.join("cmp0001.zip").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
