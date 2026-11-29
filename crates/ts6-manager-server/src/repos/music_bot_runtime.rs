//! `music_bot_runtime` repo (PURA-357).
//!
//! Persists the `music_bot::BotConfig` runtime shape so configured music
//! bots survive a process restart / image upgrade. WS-5 (PURA-123)
//! shipped the [`music_bot::BotSupervisor`] as in-memory only — every
//! bot vanished on the `kube down` / `kube play` cycle a deploy
//! performs (board report, PURA-356).
//!
//! - The REST layer ([`crate::routes::music_bots`]) writes a row on bot
//!   create and removes it on delete.
//! - `main.rs` reads the whole table at boot and re-spawns each bot into
//!   the supervisor under its original id.
//!
//! The record id IS the supervisor's `BotId` (a `u64`): the supervisor's
//! atomic counter stays the id authority, and boot seeds it past the
//! highest persisted id.

#![allow(non_snake_case)]

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use surrealdb::types::SurrealValue;
use ts6_manager_shared::music_bots::ChatCommandPolicy;

use crate::db::Database;

/// One persisted music-bot config row. Mirrors the subset of
/// `music_bot::BotConfig` the supervisor needs to re-spawn a bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
pub struct MusicBotRuntime {
    /// The supervisor-minted `BotId.0`.
    pub id: i64,
    pub name: String,
    pub serverAddr: String,
    pub identityPath: String,
    pub autoConnect: bool,
    /// Chat-command policy mode (migration 0021). `None` for a row saved
    /// before command gating; see [`MusicBotRuntime::command_policy`].
    #[serde(default)]
    pub commandMode: Option<String>,
    /// Allowed server group ids when `commandMode` is `groups`.
    #[serde(default)]
    pub commandGroups: Option<Vec<i64>>,
}

impl MusicBotRuntime {
    /// The stored chat-command policy, or `None` when nothing is stored
    /// (the bot then runs with `DEFAULT_CHAT_COMMAND_POLICY`).
    pub fn command_policy(&self) -> Option<ChatCommandPolicy> {
        match self.commandMode.as_deref()? {
            "everyone" => Some(ChatCommandPolicy::Everyone),
            "registered" => Some(ChatCommandPolicy::Registered),
            "groups" => Some(ChatCommandPolicy::Groups {
                server_group_ids: self
                    .commandGroups
                    .iter()
                    .flatten()
                    .filter_map(|id| u64::try_from(*id).ok())
                    .filter(|id| *id > 0)
                    .collect(),
            }),
            _ => None,
        }
    }
}

/// The two stored columns for a policy.
fn policy_columns(policy: &ChatCommandPolicy) -> (&'static str, Option<Vec<i64>>) {
    match policy {
        ChatCommandPolicy::Everyone => ("everyone", None),
        ChatCommandPolicy::Registered => ("registered", None),
        ChatCommandPolicy::Groups { server_group_ids } => (
            "groups",
            Some(
                server_group_ids
                    .iter()
                    .filter_map(|id| i64::try_from(*id).ok())
                    .collect(),
            ),
        ),
    }
}

const PROJECTION: &str = "
    record::id(id) AS id,
    name,
    serverAddr,
    identityPath,
    autoConnect,
    commandMode,
    commandGroups
";

/// Insert-or-replace one bot's config under its supervisor-minted
/// `BotId`. Idempotent — a second call with the same `id` overwrites the
/// row, which keeps a future bot-edit route a one-liner.
pub async fn upsert(
    db: &Database,
    id: i64,
    name: &str,
    server_addr: &str,
    identity_path: &str,
    auto_connect: bool,
) -> Result<()> {
    let sql = "
        UPSERT type::record('music_bot_runtime', $id) CONTENT {
            name: $name,
            serverAddr: $serverAddr,
            identityPath: $identityPath,
            autoConnect: $autoConnect
        };";
    db.query(sql)
        .bind(("id", id))
        .bind(("name", name.to_string()))
        .bind(("serverAddr", server_addr.to_string()))
        .bind(("identityPath", identity_path.to_string()))
        .bind(("autoConnect", auto_connect))
        .await
        .context("music_bot_runtime upsert query failed")?
        .check()
        .context("music_bot_runtime upsert reported an error")?;
    Ok(())
}

/// Every persisted bot, ordered by id ascending — the order `main.rs`
/// rehydrates them in.
pub async fn list(db: &Database) -> Result<Vec<MusicBotRuntime>> {
    let sql = format!("SELECT {PROJECTION} FROM music_bot_runtime ORDER BY id ASC;");
    let mut resp = db
        .query(sql)
        .await
        .context("music_bot_runtime list query failed")?
        .check()?;
    Ok(resp.take(0)?)
}

/// One bot's row, or `None` when it is not persisted.
pub async fn get(db: &Database, id: i64) -> Result<Option<MusicBotRuntime>> {
    let sql = format!("SELECT {PROJECTION} FROM type::record('music_bot_runtime', $id);");
    let mut resp = db
        .query(sql)
        .bind(("id", id))
        .await
        .context("music_bot_runtime get query failed")?
        .check()?;
    let rows: Vec<MusicBotRuntime> = resp.take(0)?;
    Ok(rows.into_iter().next())
}

/// Store a bot's chat-command policy on its existing row. Returns
/// `false` when the bot has no row (nothing is created).
pub async fn set_command_policy(
    db: &Database,
    id: i64,
    policy: &ChatCommandPolicy,
) -> Result<bool> {
    let (mode, groups) = policy_columns(policy);
    let sql = "
        UPDATE type::record('music_bot_runtime', $id)
            SET commandMode = $mode, commandGroups = $groups
            RETURN record::id(id) AS id;";
    let mut resp = db
        .query(sql)
        .bind(("id", id))
        .bind(("mode", mode.to_string()))
        .bind(("groups", groups))
        .await
        .context("music_bot_runtime set_command_policy query failed")?
        .check()
        .context("music_bot_runtime set_command_policy reported an error")?;
    #[derive(Deserialize, SurrealValue)]
    #[surreal(crate = "surrealdb::types")]
    struct Updated {
        #[allow(dead_code)]
        id: i64,
    }
    let updated: Vec<Updated> = resp.take(0)?;
    Ok(!updated.is_empty())
}

/// Remove a bot's persisted config so a deleted bot does not come back
/// on the next boot. A no-op if the row is already gone.
pub async fn delete(db: &Database, id: i64) -> Result<()> {
    let sql = "DELETE type::record('music_bot_runtime', $id);";
    db.query(sql)
        .bind(("id", id))
        .await
        .context("music_bot_runtime delete query failed")?
        .check()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;

    #[tokio::test]
    async fn upsert_then_list_round_trips() {
        let db = connect_in_memory().await.expect("connect");
        crate::db::migrations::run(&db).await.expect("migrations");

        upsert(&db, 1, "DJ", "ts.example.net:9987", "/data/id/bot-1", true)
            .await
            .expect("upsert 1");
        upsert(&db, 2, "Lounge", "10.0.0.5:9987", "/data/id/bot-2", false)
            .await
            .expect("upsert 2");

        let rows = list(&db).await.expect("list");
        assert_eq!(
            rows,
            vec![
                MusicBotRuntime {
                    id: 1,
                    name: "DJ".into(),
                    serverAddr: "ts.example.net:9987".into(),
                    identityPath: "/data/id/bot-1".into(),
                    autoConnect: true,
                    commandMode: None,
                    commandGroups: None,
                },
                MusicBotRuntime {
                    id: 2,
                    name: "Lounge".into(),
                    serverAddr: "10.0.0.5:9987".into(),
                    identityPath: "/data/id/bot-2".into(),
                    autoConnect: false,
                    commandMode: None,
                    commandGroups: None,
                },
            ],
        );
    }

    #[tokio::test]
    async fn upsert_overwrites_existing_row() {
        let db = connect_in_memory().await.expect("connect");
        crate::db::migrations::run(&db).await.expect("migrations");

        upsert(&db, 7, "Old", "old:9987", "/data/id/bot-7", true)
            .await
            .expect("first upsert");
        upsert(&db, 7, "Renamed", "new:9987", "/data/id/bot-7", false)
            .await
            .expect("second upsert");

        let rows = list(&db).await.expect("list");
        assert_eq!(rows.len(), 1, "same id must not create a second row");
        assert_eq!(rows[0].name, "Renamed");
        assert!(!rows[0].autoConnect);
    }

    #[tokio::test]
    async fn command_policy_round_trips_and_defaults_when_unset() {
        let db = connect_in_memory().await.expect("connect");
        crate::db::migrations::run(&db).await.expect("migrations");

        upsert(&db, 4, "DJ", "h:9987", "/data/id/bot-4", true)
            .await
            .expect("upsert");
        let row = get(&db, 4).await.expect("get").expect("row");
        assert_eq!(row.command_policy(), None, "a fresh row stores no policy");

        for policy in [
            ChatCommandPolicy::Everyone,
            ChatCommandPolicy::Registered,
            ChatCommandPolicy::Groups {
                server_group_ids: vec![6, 9],
            },
            ChatCommandPolicy::Groups {
                server_group_ids: vec![],
            },
        ] {
            assert!(set_command_policy(&db, 4, &policy).await.expect("set"));
            let row = get(&db, 4).await.expect("get").expect("row");
            assert_eq!(row.command_policy(), Some(policy.clone()));
            // `list` (boot rehydration) sees the same value.
            let listed = list(&db).await.expect("list");
            assert_eq!(listed[0].command_policy(), Some(policy));
        }

        // A bot without a row is reported, not created.
        assert!(
            !set_command_policy(&db, 99, &ChatCommandPolicy::Everyone)
                .await
                .expect("set missing")
        );
        assert!(get(&db, 99).await.expect("get").is_none());
    }

    #[tokio::test]
    async fn delete_removes_the_row() {
        let db = connect_in_memory().await.expect("connect");
        crate::db::migrations::run(&db).await.expect("migrations");

        upsert(&db, 3, "Temp", "h:9987", "/data/id/bot-3", true)
            .await
            .expect("upsert");
        delete(&db, 3).await.expect("delete");
        assert!(list(&db).await.expect("list").is_empty());

        // Deleting an absent row is a no-op, not an error.
        delete(&db, 999).await.expect("delete missing");
    }
}
