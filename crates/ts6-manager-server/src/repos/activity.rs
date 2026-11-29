//! Batched writes for coalesced activity timestamps
//! (`server_connection.lastSeenAt`, `user.lastLoginAt`).
//!
//! The only caller is [`crate::activity::ActivityRecorder::flush`]; request
//! handlers never write these fields directly any more.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};

use crate::db::Database;

/// Write every `(id, at)` pair in one transaction.
///
/// Each `UPDATE` only touches a row whose stored value is missing or older
/// than `at`, so a row that is already up to date gets no new version, and
/// a stale value never moves a timestamp backwards. `UPDATE` on a record id
/// that no longer exists (row deleted after the activity was recorded)
/// matches nothing and does not create it.
pub async fn write_batch(
    db: &Database,
    servers: &[(i64, DateTime<Utc>)],
    users: &[(i64, DateTime<Utc>)],
) -> Result<()> {
    if servers.is_empty() && users.is_empty() {
        return Ok(());
    }
    let mut sql = String::from("BEGIN TRANSACTION;\n");
    for i in 0..servers.len() {
        sql.push_str(&format!(
            "UPDATE type::record('server_connection', $s{i}) SET lastSeenAt = $s{i}at \
             WHERE lastSeenAt IS NONE OR lastSeenAt < $s{i}at RETURN NONE;\n"
        ));
    }
    for i in 0..users.len() {
        sql.push_str(&format!(
            "UPDATE type::record('user', $u{i}) SET lastLoginAt = $u{i}at \
             WHERE lastLoginAt IS NONE OR lastLoginAt < $u{i}at RETURN NONE;\n"
        ));
    }
    sql.push_str("COMMIT TRANSACTION;");

    let mut q = db.query(sql);
    for (i, (id, at)) in servers.iter().enumerate() {
        q = q
            .bind((format!("s{i}"), *id))
            .bind((format!("s{i}at"), *at));
    }
    for (i, (id, at)) in users.iter().enumerate() {
        q = q
            .bind((format!("u{i}"), *id))
            .bind((format!("u{i}at"), *at));
    }
    q.await
        .context("activity batch query failed")?
        .check()
        .context("activity batch statement failed")?;
    Ok(())
}
