//! Backups of everything the portal keeps: the database (a consistent copy,
//! made with `VACUUM INTO` while the portal runs), the settings file and the
//! public link's details. One folder per backup under `<data>\backups`, made
//! daily, the oldest removed after `keep`; optionally copied to a second
//! folder too (another drive, a synced folder).
//!
//! Restoring is done at the next start, before the database is opened: the app
//! asks for a restore (a marker file) and restarts itself.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions, Connection};

/// Files copied besides the database.
const EXTRA_FILES: [&str; 3] = ["portal.env", "tunnel.json", "install-id"];
const RESTORE_MARKER: &str = "restore-pending";
/// What SQLite may keep beside a database, named after it.
const SIDE_FILES: [&str; 3] = ["-journal", "-wal", "-shm"];
/// What marks the copy taken before an update changed the database; the number
/// of the database's last change follows it.
const BEFORE_UPDATE: &str = "-before-update-";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    /// Also copy each backup here ("" = only in the data folder).
    #[serde(default)]
    pub copy_dir: String,
    /// How many backups to keep.
    #[serde(default = "default_keep")]
    pub keep: u32,
}

fn default_keep() -> u32 {
    14
}

impl Default for Settings {
    fn default() -> Self {
        Self { copy_dir: String::new(), keep: default_keep() }
    }
}

#[derive(Serialize)]
pub struct Backup {
    pub name: String,
    /// Unix seconds.
    pub at: i64,
    pub size: u64,
}

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// The time it was made ("2026-11-14-031500"), and for a copy taken before an
/// update the mark of that.
fn valid_name(name: &str) -> bool {
    let (time, rest) = name.split_at_checked(17).unwrap_or((name, "-"));
    let number = rest.strip_prefix(BEFORE_UPDATE).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    time.len() == 17 && time.bytes().all(|b| b.is_ascii_digit() || b == b'-') && (rest.is_empty() || number)
}

/// Make a backup now; returns its name ("2026-11-14-031500").
pub async fn make(pool: &sqlx::SqlitePool, data_dir: &Path, settings: &Settings) -> Result<String> {
    make_with(pool, data_dir, settings, true).await
}

/// A backup that removes no older ones (taken just before a restore, which
/// must not remove the backup being restored).
pub async fn make_keeping_all(pool: &sqlx::SqlitePool, data_dir: &Path, settings: &Settings) -> Result<String> {
    make_with(pool, data_dir, settings, false).await
}

/// Before an update changes the database: keep a copy of it as it is, which
/// the version before the update can still use. Nothing for a new database, or
/// when there is nothing to change. The error stops the start, with the
/// database untouched: a change to it cannot be undone without this copy, and
/// the version installed before still runs on it.
pub async fn copy_before_update(pool: &sqlx::SqlitePool, data_dir: &Path, migrator: &sqlx::migrate::Migrator) -> Result<()> {
    let recorded: Option<i64> = sqlx::query_scalar("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'")
        .fetch_optional(pool)
        .await?;
    if recorded.is_none() {
        return Ok(());
    }
    let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await?;
    let Some(&last) = applied.last() else { return Ok(()) };
    if migrator.iter().all(|m| m.migration_type.is_down_migration() || applied.contains(&m.version)) {
        return Ok(());
    }
    let kind = format!("{BEFORE_UPDATE}{last}");
    let settings = crate::settings::backups(pool).await;
    let name = make_named(pool, data_dir, &settings, false, &kind)
        .await
        .context("the update was not applied, because no copy of the data could be made first. Free some disk space and start again, or install the previous version: the data has not been changed")?;
    tracing::info!("copied the data to backups\\{name} before updating the database");
    // Another start may have updated the database while this one waited for a name.
    let copy = dir(data_dir).join(&name);
    let mut made = SqliteConnectOptions::new().filename(copy.join("portal.db")).read_only(true).connect().await?;
    let at: Option<i64> = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations").fetch_one(&mut made).await?;
    made.close().await?;
    if at != Some(last) {
        std::fs::remove_dir_all(copy)?;
        return Ok(());
    }
    // Per state of the database, the first copy (from the update) and the newest stay: repeated starts must not fill the disk.
    let same: Vec<Backup> = list(data_dir).into_iter().filter(|b| b.name.ends_with(&kind)).collect();
    for older in same.iter().take(same.len().saturating_sub(1)).skip(1) {
        if let Err(e) = std::fs::remove_dir_all(dir(data_dir).join(&older.name)) {
            tracing::warn!("removing the older copy {}: {e}", older.name);
        }
    }
    Ok(())
}

async fn make_with(pool: &sqlx::SqlitePool, data_dir: &Path, settings: &Settings, prune_old: bool) -> Result<String> {
    make_named(pool, data_dir, settings, prune_old, "").await
}

async fn make_named(pool: &sqlx::SqlitePool, data_dir: &Path, settings: &Settings, prune_old: bool, kind: &str) -> Result<String> {
    // Named after the time to the second; two in one second wait for the next.
    // Making the folder claims the name, so only its maker ever removes it.
    tokio::fs::create_dir_all(dir(data_dir)).await?;
    let (name, target) = loop {
        let t = crate::clock::now();
        let name = format!("{:04}-{:02}-{:02}-{:02}{:02}{:02}{kind}", t.year, t.month, t.day, t.hour, t.minute, t.second);
        let target = dir(data_dir).join(&name);
        match tokio::fs::create_dir(&target).await {
            Ok(()) => break (name, target),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => tokio::time::sleep(std::time::Duration::from_millis(300)).await,
            Err(e) => return Err(e.into()),
        }
    };
    if let Err(e) = write_into(pool, data_dir, &target).await {
        // Half a backup must not look like one.
        let _ = tokio::fs::remove_dir_all(&target).await;
        return Err(e);
    }
    if prune_old {
        prune(&dir(data_dir), settings.keep)?;
    }
    if prune_old && !settings.copy_dir.trim().is_empty() {
        let copy = PathBuf::from(settings.copy_dir.trim()).join("Access Portal backups");
        let result = copy_folder(&target, &copy.join(&name)).and_then(|_| prune(&copy, settings.keep));
        if let Err(e) = result {
            tracing::warn!("copying the backup to {}: {e:#}", copy.display());
            bail!("Backed up, but copying to {} failed: {e}", copy.display());
        }
    }
    tracing::info!("backup {name} made");
    Ok(name)
}

/// The database and the files beside it, into the folder of one backup.
async fn write_into(pool: &sqlx::SqlitePool, data_dir: &Path, target: &Path) -> Result<()> {
    // A consistent copy of the live database.
    sqlx::query("VACUUM INTO ?")
        .bind(target.join("portal.db").display().to_string())
        .execute(pool)
        .await
        .context("copying the database")?;
    for file in EXTRA_FILES {
        let from = data_dir.join(file);
        if from.exists() {
            tokio::fs::copy(&from, target.join(file)).await.with_context(|| format!("copying {file}"))?;
        }
    }
    Ok(())
}

fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        std::fs::copy(entry.path(), to.join(entry.file_name()))?;
    }
    Ok(())
}

/// Keep the newest `keep` backups in `folder`, and besides them the newest
/// copy from before an update: it is the way back to the older version.
fn prune(folder: &Path, keep: u32) -> Result<()> {
    let mut names: Vec<String> = match std::fs::read_dir(folder) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| valid_name(n))
            .collect(),
        Err(_) => return Ok(()),
    };
    names.sort();
    if let Some(i) = names.iter().rposition(|n| n.contains(BEFORE_UPDATE)) {
        names.remove(i);
    }
    let extra = names.len().saturating_sub(keep.max(1) as usize);
    for name in &names[..extra] {
        // A file written a moment ago can be held briefly (by antivirus, say).
        for attempt in 0..5 {
            match std::fs::remove_dir_all(folder.join(name)) {
                Ok(()) => break,
                Err(_) if attempt < 4 => std::thread::sleep(std::time::Duration::from_millis(200)),
                Err(e) => tracing::warn!("removing old backup {name}: {e}"),
            }
        }
    }
    Ok(())
}

/// Backups in the data folder, newest first.
pub fn list(data_dir: &Path) -> Vec<Backup> {
    let mut out: Vec<Backup> = std::fs::read_dir(dir(data_dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok().filter(|n| valid_name(n))?;
            let db = e.path().join("portal.db");
            let meta = std::fs::metadata(&db).ok()?;
            let at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            Some(Backup { name, at, size: meta.len() })
        })
        .collect();
    out.sort_by(|a, b| b.name.cmp(&a.name));
    out
}

/// Ask for `name` to be restored at the next start.
pub fn request_restore(data_dir: &Path, name: &str) -> Result<()> {
    if !valid_name(name) || !dir(data_dir).join(name).join("portal.db").exists() {
        bail!("That backup doesn't exist.");
    }
    // What an earlier restore kept makes way: from here on, a kept file is
    // this request's, and is not written over if the restore runs twice.
    let db = SIDE_FILES.iter().chain([&""]).map(|suffix| format!("portal.db.before-restore{suffix}"));
    for old in db.chain(EXTRA_FILES.map(|file| format!("{file}.before-restore"))) {
        remove_if_there(&data_dir.join(old))?;
    }
    std::fs::write(data_dir.join(RESTORE_MARKER), name)?;
    Ok(())
}

/// At start, before the database is opened: put a requested backup in place.
/// The files it replaces are kept next to it with a `.before-restore` suffix.
pub fn restore_if_requested(data_dir: &Path) -> Result<()> {
    let marker = data_dir.join(RESTORE_MARKER);
    let Ok(name) = std::fs::read_to_string(&marker) else { return Ok(()) };
    let result = restore(data_dir, name.trim());
    let (live, kept) = (data_dir.join("portal.db"), data_dir.join("portal.db.before-restore"));
    if result.is_err() && !live.exists() && kept.exists() {
        // The old database goes back, its journal first.
        for suffix in SIDE_FILES {
            let _ = std::fs::rename(data_dir.join(format!("portal.db.before-restore{suffix}")), data_dir.join(format!("portal.db{suffix}")));
        }
        std::fs::rename(kept, live).context("putting the database back")?;
    }
    // Removed only now: a restore cut off half-way is done again at the next
    // start, and one that failed is not tried for ever.
    let _ = std::fs::remove_file(&marker);
    result
}

fn restore(data_dir: &Path, name: &str) -> Result<()> {
    let from = dir(data_dir).join(name);
    if !valid_name(name) || !from.join("portal.db").exists() {
        bail!("the backup to restore ({name}) is missing");
    }
    for file in std::iter::once("portal.db").chain(EXTRA_FILES) {
        let source = from.join(file);
        if !source.exists() {
            continue;
        }
        let live = data_dir.join(file);
        let kept = data_dir.join(format!("{file}.before-restore"));
        let new = data_dir.join(format!("{file}.restoring"));
        let keep = live.exists() && !kept.exists();
        if keep && file != "portal.db" {
            std::fs::copy(&live, &new)?;
            std::fs::rename(&new, &kept)?;
        }
        // Copied beside it first, then put in its place in one step.
        std::fs::copy(&source, &new).with_context(|| format!("restoring {file}"))?;
        if file == "portal.db" {
            // Moved aside, not deleted: a database that is held fails here with
            // nothing changed. Its journal (or write-ahead files) goes with it,
            // or it would be played into the restored one.
            if keep {
                std::fs::rename(&live, &kept).context("moving portal.db aside")?;
            }
            for suffix in SIDE_FILES {
                let side = data_dir.join(format!("portal.db{suffix}"));
                if side.exists() {
                    std::fs::rename(side, data_dir.join(format!("portal.db.before-restore{suffix}")))
                        .with_context(|| format!("moving portal.db{suffix} aside"))?;
                }
            }
        }
        std::fs::rename(&new, &live).with_context(|| format!("restoring {file}"))?;
    }
    tracing::warn!("restored backup {name}");
    Ok(())
}

fn remove_if_there(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", file.display())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::migrate::{Migration, MigrationType, Migrator};

    #[test]
    fn a_copy_made_before_an_update_is_a_backup_too() {
        for name in ["2026-11-14-031500", "2026-11-14-031500-before-update-7"] {
            assert!(valid_name(name), "{name}");
        }
        for name in ["2026-11-14-03150", "2026-11-14-031500-before-update-", r"2026-11-14-031500\..", "2026-11-14-031500x", ""] {
            assert!(!valid_name(name), "{name}");
        }
    }

    fn migrator(count: i64) -> Migrator {
        let all = [
            "CREATE TABLE app_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL); CREATE TABLE t (a TEXT);",
            "ALTER TABLE t ADD COLUMN b TEXT;",
        ];
        let migrations = (0..count).map(|i| Migration::new(i + 1, "m".into(), MigrationType::Simple, all[i as usize].into(), false));
        Migrator { migrations: migrations.collect::<Vec<_>>().into(), ..Migrator::DEFAULT }
    }

    #[tokio::test]
    async fn the_data_is_copied_only_before_a_change() {
        let data = std::env::temp_dir().join(format!("ap-before-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("portal.env"), "SECRET=1").unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(data.join("portal.db")).create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        // A new database, then the same version again.
        for _ in 0..2 {
            copy_before_update(&pool, &data, &migrator(1)).await.unwrap();
            migrator(1).run(&pool).await.unwrap();
        }
        assert!(list(&data).is_empty());
        sqlx::query("INSERT INTO t (a) VALUES ('kept')").execute(&pool).await.unwrap();

        // No room for the copy (a file where the folder belongs): no start.
        std::fs::write(dir(&data), "").unwrap();
        assert!(copy_before_update(&pool, &data, &migrator(2)).await.is_err());
        std::fs::remove_file(dir(&data)).unwrap();

        copy_before_update(&pool, &data, &migrator(2)).await.unwrap();
        let first = list(&data)[0].name.clone();
        // Started again and again after a failed update: the first and the
        // newest copy stay.
        for _ in 0..2 {
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            copy_before_update(&pool, &data, &migrator(2)).await.unwrap();
        }
        let copies = list(&data);
        assert_eq!(copies.len(), 2);
        assert_eq!(copies[1].name, first);
        assert!(copies[0].name.ends_with("-before-update-1"), "{}", copies[0].name);
        let copy = dir(&data).join(&copies[0].name);
        assert_eq!(std::fs::read_to_string(copy.join("portal.env")).unwrap(), "SECRET=1");
        migrator(2).run(&pool).await.unwrap();
        // The copy is as the older version left it.
        let old = sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(copy.join("portal.db"))).await.unwrap();
        migrator(1).run(&old).await.unwrap();
        let a: String = sqlx::query_scalar("SELECT a FROM t").fetch_one(&old).await.unwrap();
        assert_eq!(a, "kept");
        old.close().await;
        pool.close().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let data = std::env::temp_dir().join(format!("ap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        data
    }

    async fn open(db: &Path) -> sqlx::SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(db).create_if_missing(true);
        sqlx::SqlitePool::connect_with(options).await.unwrap()
    }

    #[tokio::test]
    async fn backups_made_at_the_same_time_all_stay() {
        let data = scratch("same-second");
        let pool = open(&data.join("portal.db")).await;
        sqlx::query("CREATE TABLE t (a TEXT)").execute(&pool).await.unwrap();
        let settings = Settings::default();
        let make = || make(&pool, &data, &settings);
        let (a, b, c) = tokio::join!(make(), make(), make());
        let names = [a.unwrap(), b.unwrap(), c.unwrap()];
        for name in &names {
            assert!(dir(&data).join(name).join("portal.db").exists(), "{name}");
        }
        assert_eq!(list(&data).len(), 3);
        pool.close().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn the_newest_copy_from_before_an_update_is_not_pruned() {
        // Also the second folder: it is pruned by the same function.
        let folder = scratch("prune");
        let names = [
            "2026-11-01-000000-before-update-6",
            "2026-11-02-000000",
            "2026-11-03-000000-before-update-7",
            "2026-11-04-000000",
            "2026-11-05-000000",
            "2026-11-06-000000",
        ];
        for name in names {
            std::fs::create_dir(folder.join(name)).unwrap();
        }
        prune(&folder, 2).unwrap();
        let mut left: Vec<String> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, [names[2], names[4], names[5]]);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn a_restore_does_not_get_the_old_journal() {
        let data = scratch("restore-journal");
        let live = data.join("portal.db");
        let pool = open(&live).await;
        let mut one = pool.acquire().await.unwrap();
        for sql in [
            "PRAGMA cache_size = 1",
            "CREATE TABLE t (a TEXT)",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200) INSERT INTO t SELECT printf('%.1000c', 'x') FROM n",
        ] {
            sqlx::query(sql).execute(&mut *one).await.unwrap();
        }
        let name = make(&pool, &data, &Settings::default()).await.unwrap();
        // A write cut off half-way: the files as they are in the middle of it.
        for sql in ["BEGIN", "UPDATE t SET a = printf('%.1000c', 'y')"] {
            sqlx::query(sql).execute(&mut *one).await.unwrap();
        }
        let journal = data.join("portal.db-journal");
        let cut = (std::fs::read(&live).unwrap(), std::fs::read(&journal).unwrap());
        drop(one);
        pool.close().await;
        std::fs::write(&live, cut.0).unwrap();
        std::fs::write(&journal, cut.1).unwrap();

        request_restore(&data, &name).unwrap();
        restore_if_requested(&data).unwrap();
        assert!(!journal.exists());
        assert!(!data.join(RESTORE_MARKER).exists());
        assert!(!data.join("portal.db.restoring").exists());
        assert_eq!(std::fs::read(&live).unwrap(), std::fs::read(dir(&data).join(&name).join("portal.db")).unwrap());
        let pool = open(&live).await;
        let check: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&pool).await.unwrap();
        assert_eq!(check, "ok");
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM t WHERE a LIKE 'x%'").fetch_one(&pool).await.unwrap();
        assert_eq!(kept, 200);
        pool.close().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// A data folder with stand-in files and one backup to restore.
    fn restorable(name: &str) -> (PathBuf, &'static str) {
        let data = scratch(name);
        let backup = "2026-11-14-031500";
        std::fs::create_dir_all(dir(&data).join(backup)).unwrap();
        for file in ["portal.db", "portal.env"] {
            std::fs::write(dir(&data).join(backup).join(file), "backup").unwrap();
            std::fs::write(data.join(file), "current").unwrap();
        }
        (data, backup)
    }

    fn read(data: &Path, file: &str) -> String {
        std::fs::read_to_string(data.join(file)).unwrap_or_default()
    }

    #[test]
    fn a_failed_restore_leaves_the_database_and_its_journal() {
        let (data, backup) = restorable("restore-fails");
        std::fs::write(data.join("portal.db-journal"), "journal").unwrap();
        std::fs::write(data.join("portal.db-wal"), "wal").unwrap();
        request_restore(&data, backup).unwrap();
        // The second side file cannot be moved (a folder is in the way).
        std::fs::create_dir_all(data.join("portal.db.before-restore-wal").join("x")).unwrap();
        assert!(restore_if_requested(&data).is_err());
        assert_eq!(read(&data, "portal.db"), "current");
        assert_eq!(read(&data, "portal.db-journal"), "journal");
        assert!(!data.join(RESTORE_MARKER).exists());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn a_repeated_restore_keeps_what_was_there_before() {
        let (data, backup) = restorable("restore-twice");
        std::fs::write(data.join("portal.db-journal"), "journal").unwrap();
        request_restore(&data, backup).unwrap();
        // Cut off just after the database was moved aside.
        std::fs::rename(data.join("portal.db"), data.join("portal.db.before-restore")).unwrap();
        // Then again, cut off with all files in place but the request still there.
        for _ in 0..2 {
            std::fs::write(data.join(RESTORE_MARKER), backup).unwrap();
            restore_if_requested(&data).unwrap();
            assert_eq!(read(&data, "portal.db"), "backup");
            assert_eq!(read(&data, "portal.db.before-restore"), "current");
            assert_eq!(read(&data, "portal.db.before-restore-journal"), "journal");
            assert_eq!(read(&data, "portal.env.before-restore"), "current");
        }
        // A new request keeps what is there now.
        std::fs::write(data.join("portal.db"), "later").unwrap();
        request_restore(&data, backup).unwrap();
        restore_if_requested(&data).unwrap();
        assert_eq!(read(&data, "portal.db.before-restore"), "later");
        assert_eq!(read(&data, "portal.env.before-restore"), "backup");
        assert!(!data.join("portal.db.before-restore-journal").exists());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn a_copy_of_an_already_updated_database_is_dropped() {
        let data = scratch("updated-meanwhile");
        let pool = open(&data.join("portal.db")).await;
        migrator(1).run(&pool).await.unwrap();
        // The name of this second is taken, so the copy has to wait for one,
        // and another start updates the database meanwhile.
        let second = crate::clock::now().second;
        while crate::clock::now().second == second {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let t = crate::clock::now();
        let taken = format!("{:04}-{:02}-{:02}-{:02}{:02}{:02}{BEFORE_UPDATE}1", t.year, t.month, t.day, t.hour, t.minute, t.second);
        std::fs::create_dir_all(dir(&data).join(taken)).unwrap();
        let newer = migrator(2);
        let (copy, update) = tokio::join!(copy_before_update(&pool, &data, &newer), async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            migrator(2).run(&pool).await
        });
        copy.unwrap();
        update.unwrap();
        assert!(list(&data).is_empty());
        pool.close().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
