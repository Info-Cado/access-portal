//! The activity log: sign-ins, sessions, print jobs, transfers and admin
//! actions, shown on the app's Activity screen. Kept for `KEEP_DAYS`.
//!
//! Writing an entry never fails the action it describes: errors are logged.

use serde::Serialize;
use sqlx::SqlitePool;

pub const KEEP_DAYS: i64 = 180;

/// Who did something, and from where; cheap to clone into a session.
#[derive(Clone)]
pub struct Actor {
    pub pool: SqlitePool,
    pub user_id: Option<i64>,
    pub username: String,
    pub address: String,
}

impl Actor {
    pub fn new(pool: &SqlitePool, user: &crate::models::User, address: &str) -> Self {
        Self { pool: pool.clone(), user_id: Some(user.id), username: user.username.clone(), address: address.to_string() }
    }

    pub async fn log(&self, kind: &str, detail: &str) {
        log(&self.pool, self.user_id, &self.username, kind, detail, &self.address).await;
    }

    /// For places that can't wait (synchronous code, or mid-stream).
    pub fn spawn(&self, kind: &str, detail: impl Into<String>) {
        let me = self.clone();
        let (kind, detail) = (kind.to_string(), detail.into());
        tokio::spawn(async move { me.log(&kind, &detail).await });
    }
}

pub async fn log(pool: &SqlitePool, user_id: Option<i64>, username: &str, kind: &str, detail: &str, address: &str) {
    let result = sqlx::query("INSERT INTO activity (at, user_id, username, kind, detail, address) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(crate::db::now())
        .bind(user_id)
        .bind(username)
        .bind(kind)
        .bind(detail)
        .bind(address)
        .execute(pool)
        .await;
    if let Err(e) = result {
        tracing::warn!("writing the activity log: {e:#}");
    }
}

/// [`crate::host::prepare_sign_in`], with what it did written down. `None`:
/// the account must not be signed in (that is written down too); else whether
/// it is restricted.
pub async fn prepare_sign_in(pool: &SqlitePool, user_id: Option<i64>, username: &str, account: &str, address: &str) -> Option<bool> {
    let prepared = crate::host::prepare_sign_in(account).await;
    note_prepared(pool, user_id, username, account, address, prepared).await
}

async fn note_prepared(
    pool: &SqlitePool,
    user_id: Option<i64>,
    username: &str,
    account: &str,
    address: &str,
    prepared: crate::host::Prepared,
) -> Option<bool> {
    for detail in &prepared.done {
        log(pool, user_id, username, "restriction", detail, address).await;
    }
    for why in &prepared.problems {
        tracing::warn!("preparing the sign-in of {account}: {why}");
        let detail = format!("Could not check everything that could undo the restriction of {account}. {why}");
        // Once for each account and reason, not at every sign-in.
        let noted = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM activity WHERE kind = 'restriction' AND username = ?1 AND detail = ?2")
            .bind(username)
            .bind(&detail)
            .fetch_one(pool)
            .await
            .is_ok_and(|n| n > 0);
        if !noted {
            log(pool, user_id, username, "restriction", &detail, address).await;
        }
    }
    if prepared.refused.is_empty() {
        return Some(prepared.restricted);
    }
    let why = prepared.refused.join(" ");
    tracing::warn!("not signing {account} in: {why}");
    let detail = format!("The restriction of {account} could not be secured, so it was not signed in. {why}");
    log(pool, user_id, username, "restriction", &detail, address).await;
    None
}

/// An administrator's action on a user (or on the portal, without one).
pub async fn admin(pool: &SqlitePool, user: Option<&crate::models::User>, detail: &str) {
    log(pool, user.map(|u| u.id), user.map(|u| u.username.as_str()).unwrap_or(""), "admin", detail, "this computer").await;
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Entry {
    pub id: i64,
    pub at: i64,
    pub user_id: Option<i64>,
    pub username: String,
    pub kind: String,
    pub detail: String,
    pub address: String,
}

/// Newest first; `before` pages back from an entry id.
pub async fn list(pool: &SqlitePool, user_id: Option<i64>, before: Option<i64>, limit: i64) -> anyhow::Result<Vec<Entry>> {
    let rows = sqlx::query_as::<_, Entry>(
        "SELECT id, at, user_id, username, kind, detail, address FROM activity
         WHERE (?1 IS NULL OR user_id = ?1) AND (?2 IS NULL OR id < ?2)
         ORDER BY id DESC LIMIT ?3",
    )
    .bind(user_id)
    .bind(before)
    .bind(limit.clamp(1, 5000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn delete_old(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM activity WHERE at < ?")
        .bind(crate::db::now() - KEEP_DAYS * 86_400)
        .execute(pool)
        .await?;
    Ok(())
}

/// "2 h 5 min", "4 min", "40 s".
pub fn duration(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        return format!("{secs} s");
    }
    let m = secs / 60;
    if m < 60 {
        return format!("{m} min");
    }
    if m % 60 == 0 {
        format!("{} h", m / 60)
    } else {
        format!("{} h {} min", m / 60, m % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Prepared;

    #[tokio::test]
    async fn a_step_that_failed_is_written_once_and_only_a_way_out_refuses() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let prepared = |problems: &[&str], refused: &[&str]| Prepared {
            problems: problems.iter().map(|s| s.to_string()).collect(),
            refused: refused.iter().map(|s| s.to_string()).collect(),
            restricted: true,
            ..Default::default()
        };
        let count = || async { list(&pool, None, None, 50).await.unwrap().len() };
        for _ in 0..3 {
            let ready = note_prepared(&pool, None, "anita", "anita", "here", prepared(&["The file is busy."], &[])).await;
            assert_eq!(ready, Some(true));
        }
        assert_eq!(count().await, 1);
        note_prepared(&pool, None, "anita", "anita", "here", prepared(&["Another reason."], &[])).await;
        note_prepared(&pool, None, "ravi", "ravi", "here", prepared(&["The file is busy."], &[])).await;
        assert_eq!(count().await, 3);
        assert_eq!(note_prepared(&pool, None, "anita", "anita", "here", prepared(&[], &["Still there."])).await, None);
        assert_eq!(count().await, 4);
    }
}
