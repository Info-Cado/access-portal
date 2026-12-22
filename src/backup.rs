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

/// Files copied besides the database.
const EXTRA_FILES: [&str; 3] = ["portal.env", "tunnel.json", "install-id"];
const RESTORE_MARKER: &str = "restore-pending";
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
    // One per state of the database: a start that fails again and again must
    // not fill the disk.
    for older in list(data_dir).iter().filter(|b| b.name.ends_with(&kind) && b.name != name) {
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
    let (name, target) = loop {
        let t = crate::clock::now();
        let name = format!("{:04}-{:02}-{:02}-{:02}{:02}{:02}{kind}", t.year, t.month, t.day, t.hour, t.minute, t.second);
        let target = dir(data_dir).join(&name);
        if !target.exists() {
            break (name, target);
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    };
    tokio::fs::create_dir_all(&target).await?;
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

/// Keep the newest `keep` backups in `folder`.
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
    std::fs::write(data_dir.join(RESTORE_MARKER), name)?;
    Ok(())
}

/// At start, before the database is opened: put a requested backup in place.
/// The files it replaces are kept next to it with a `.before-restore` suffix.
pub fn restore_if_requested(data_dir: &Path) -> Result<()> {
    let marker = data_dir.join(RESTORE_MARKER);
    let Ok(name) = std::fs::read_to_string(&marker) else { return Ok(()) };
    let _ = std::fs::remove_file(&marker);
    let name = name.trim();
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
        if live.exists() {
            std::fs::copy(&live, data_dir.join(format!("{file}.before-restore")))?;
        }
        std::fs::copy(&source, &live).with_context(|| format!("restoring {file}"))?;
    }
    // The old database's write-ahead files belong to the replaced copy.
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(data_dir.join(format!("portal.db{suffix}")));
    }
    tracing::warn!("restored backup {name}");
    Ok(())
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
        // Started again after a failed update: still one copy.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        copy_before_update(&pool, &data, &migrator(2)).await.unwrap();
        let copies = list(&data);
        assert_eq!(copies.len(), 1);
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
}
