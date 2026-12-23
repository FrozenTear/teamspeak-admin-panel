//! SurrealKV implementation of [`ts6_grok_core::BindingStore`].
//!
//! Ciphertext is stored as written by grok-core. This repo never logs
//! webhook secrets or master-key material.

#![allow(non_snake_case)]

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use surrealdb::types::SurrealValue;
use ts6_grok_core::{
    BindingStore, StoreError, StoredPairingNonce, StoredServerBinding, StoredUserBinding,
};

use crate::db::Database;

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
struct UserRow {
    tsServerUid: String,
    tsUserUid: String,
    webhookUrl: String,
    webhookSecretEnc: String,
    botAliases: Vec<String>,
    sharedAllowlist: Vec<String>,
    voiceWakeEnabled: bool,
    visionOptInAllowed: bool,
    lastVerifiedAt: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
struct ServerRow {
    tsServerUid: String,
    webhookUrl: String,
    webhookSecretEnc: String,
    lastVerifiedAt: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
struct NonceRow {
    nonceHash: String,
    tsServerUid: String,
    tsUserUid: String,
    serverDisplayName: Option<String>,
    userDisplayName: Option<String>,
    clientId: Option<i64>,
    expiresAt: DateTime<Utc>,
    consumed: bool,
}

fn store_err(err: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(err.to_string())
}

fn user_from_row(row: UserRow) -> StoredUserBinding {
    StoredUserBinding {
        ts_server_uid: row.tsServerUid,
        ts_user_uid: row.tsUserUid,
        webhook_url: row.webhookUrl,
        webhook_secret_enc: row.webhookSecretEnc,
        bot_aliases: row.botAliases,
        shared_allowlist: row.sharedAllowlist,
        voice_wake_enabled: row.voiceWakeEnabled,
        vision_opt_in_allowed: row.visionOptInAllowed,
        last_verified_at: row.lastVerifiedAt,
    }
}

fn server_from_row(row: ServerRow) -> StoredServerBinding {
    StoredServerBinding {
        ts_server_uid: row.tsServerUid,
        webhook_url: row.webhookUrl,
        webhook_secret_enc: row.webhookSecretEnc,
        last_verified_at: row.lastVerifiedAt,
    }
}

fn nonce_from_row(row: NonceRow) -> StoredPairingNonce {
    StoredPairingNonce {
        nonce_hash: row.nonceHash,
        ts_server_uid: row.tsServerUid,
        ts_user_uid: row.tsUserUid,
        server_display_name: row.serverDisplayName,
        user_display_name: row.userDisplayName,
        client_id: row.clientId.and_then(|v| u16::try_from(v).ok()),
        expires_at: row.expiresAt,
        consumed: row.consumed,
    }
}

/// Surreal-backed binding store.
#[derive(Clone)]
pub struct SurrealBindingStore {
    db: std::sync::Arc<Database>,
}

impl SurrealBindingStore {
    pub fn new(db: std::sync::Arc<Database>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl BindingStore for SurrealBindingStore {
    async fn put_user_binding(&self, record: StoredUserBinding) -> Result<(), StoreError> {
        put_user(&self.db, record).await.map_err(store_err)
    }

    async fn get_user_binding(
        &self,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<Option<StoredUserBinding>, StoreError> {
        get_user(&self.db, ts_server_uid, ts_user_uid)
            .await
            .map_err(store_err)
    }

    async fn delete_user_binding(
        &self,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<bool, StoreError> {
        delete_user(&self.db, ts_server_uid, ts_user_uid)
            .await
            .map_err(store_err)
    }

    async fn list_user_bindings(&self) -> Result<Vec<StoredUserBinding>, StoreError> {
        list_users(&self.db).await.map_err(store_err)
    }

    async fn put_server_binding(&self, record: StoredServerBinding) -> Result<(), StoreError> {
        put_server(&self.db, record).await.map_err(store_err)
    }

    async fn get_server_binding(
        &self,
        ts_server_uid: &str,
    ) -> Result<Option<StoredServerBinding>, StoreError> {
        get_server(&self.db, ts_server_uid).await.map_err(store_err)
    }

    async fn delete_server_binding(&self, ts_server_uid: &str) -> Result<bool, StoreError> {
        delete_server(&self.db, ts_server_uid)
            .await
            .map_err(store_err)
    }

    async fn list_server_bindings(&self) -> Result<Vec<StoredServerBinding>, StoreError> {
        list_servers(&self.db).await.map_err(store_err)
    }

    async fn put_pairing_nonce(&self, record: StoredPairingNonce) -> Result<(), StoreError> {
        put_nonce(&self.db, record).await.map_err(store_err)
    }

    async fn get_pairing_nonce(
        &self,
        nonce_hash: &str,
    ) -> Result<Option<StoredPairingNonce>, StoreError> {
        get_nonce(&self.db, nonce_hash, false)
            .await
            .map_err(store_err)
    }

    async fn consume_pairing_nonce(
        &self,
        nonce_hash: &str,
    ) -> Result<Option<StoredPairingNonce>, StoreError> {
        consume_nonce(&self.db, nonce_hash).await.map_err(store_err)
    }
}

async fn put_user(db: &Database, record: StoredUserBinding) -> Result<()> {
    db.query(
        "DELETE grok_user_binding WHERE tsServerUid = $sid AND tsUserUid = $uid;
         CREATE grok_user_binding CONTENT {
            tsServerUid: $sid,
            tsUserUid: $uid,
            webhookUrl: $url,
            webhookSecretEnc: $enc,
            botAliases: $aliases,
            sharedAllowlist: $allow,
            voiceWakeEnabled: $wake,
            visionOptInAllowed: $vision,
            lastVerifiedAt: $verified
         };",
    )
    .bind(("sid", record.ts_server_uid))
    .bind(("uid", record.ts_user_uid))
    .bind(("url", record.webhook_url))
    .bind(("enc", record.webhook_secret_enc))
    .bind(("aliases", record.bot_aliases))
    .bind(("allow", record.shared_allowlist))
    .bind(("wake", record.voice_wake_enabled))
    .bind(("vision", record.vision_opt_in_allowed))
    .bind(("verified", record.last_verified_at))
    .await
    .context("grok_user_binding upsert failed")?
    .check()?;
    Ok(())
}

async fn get_user(
    db: &Database,
    ts_server_uid: &str,
    ts_user_uid: &str,
) -> Result<Option<StoredUserBinding>> {
    let mut resp = db
        .query(
            "SELECT tsServerUid, tsUserUid, webhookUrl, webhookSecretEnc, botAliases,
                    sharedAllowlist, voiceWakeEnabled, visionOptInAllowed, lastVerifiedAt
             FROM grok_user_binding
             WHERE tsServerUid = $sid AND tsUserUid = $uid
             LIMIT 1;",
        )
        .bind(("sid", ts_server_uid.to_string()))
        .bind(("uid", ts_user_uid.to_string()))
        .await?
        .check()?;
    let row: Option<UserRow> = resp.take(0)?;
    Ok(row.map(user_from_row))
}

async fn delete_user(db: &Database, ts_server_uid: &str, ts_user_uid: &str) -> Result<bool> {
    let existing = get_user(db, ts_server_uid, ts_user_uid).await?;
    db.query("DELETE grok_user_binding WHERE tsServerUid = $sid AND tsUserUid = $uid;")
        .bind(("sid", ts_server_uid.to_string()))
        .bind(("uid", ts_user_uid.to_string()))
        .await?
        .check()?;
    Ok(existing.is_some())
}

async fn list_users(db: &Database) -> Result<Vec<StoredUserBinding>> {
    let mut resp = db
        .query(
            "SELECT tsServerUid, tsUserUid, webhookUrl, webhookSecretEnc, botAliases,
                    sharedAllowlist, voiceWakeEnabled, visionOptInAllowed, lastVerifiedAt
             FROM grok_user_binding
             ORDER BY tsServerUid ASC, tsUserUid ASC;",
        )
        .await?
        .check()?;
    let rows: Vec<UserRow> = resp.take(0)?;
    Ok(rows.into_iter().map(user_from_row).collect())
}

async fn put_server(db: &Database, record: StoredServerBinding) -> Result<()> {
    db.query(
        "DELETE grok_server_binding WHERE tsServerUid = $sid;
         CREATE grok_server_binding CONTENT {
            tsServerUid: $sid,
            webhookUrl: $url,
            webhookSecretEnc: $enc,
            lastVerifiedAt: $verified
         };",
    )
    .bind(("sid", record.ts_server_uid))
    .bind(("url", record.webhook_url))
    .bind(("enc", record.webhook_secret_enc))
    .bind(("verified", record.last_verified_at))
    .await?
    .check()?;
    Ok(())
}

async fn get_server(db: &Database, ts_server_uid: &str) -> Result<Option<StoredServerBinding>> {
    let mut resp = db
        .query(
            "SELECT tsServerUid, webhookUrl, webhookSecretEnc, lastVerifiedAt
             FROM grok_server_binding WHERE tsServerUid = $sid LIMIT 1;",
        )
        .bind(("sid", ts_server_uid.to_string()))
        .await?
        .check()?;
    let row: Option<ServerRow> = resp.take(0)?;
    Ok(row.map(server_from_row))
}

async fn delete_server(db: &Database, ts_server_uid: &str) -> Result<bool> {
    let existing = get_server(db, ts_server_uid).await?;
    db.query("DELETE grok_server_binding WHERE tsServerUid = $sid;")
        .bind(("sid", ts_server_uid.to_string()))
        .await?
        .check()?;
    Ok(existing.is_some())
}

async fn list_servers(db: &Database) -> Result<Vec<StoredServerBinding>> {
    let mut resp = db
        .query(
            "SELECT tsServerUid, webhookUrl, webhookSecretEnc, lastVerifiedAt
             FROM grok_server_binding ORDER BY tsServerUid ASC;",
        )
        .await?
        .check()?;
    let rows: Vec<ServerRow> = resp.take(0)?;
    Ok(rows.into_iter().map(server_from_row).collect())
}

async fn put_nonce(db: &Database, record: StoredPairingNonce) -> Result<()> {
    db.query(
        "DELETE grok_pairing_nonce WHERE nonceHash = $hash;
         CREATE grok_pairing_nonce CONTENT {
            nonceHash: $hash,
            tsServerUid: $sid,
            tsUserUid: $uid,
            serverDisplayName: $serverName,
            userDisplayName: $userName,
            clientId: $clid,
            expiresAt: $expires,
            consumed: $consumed
         };",
    )
    .bind(("hash", record.nonce_hash))
    .bind(("sid", record.ts_server_uid))
    .bind(("uid", record.ts_user_uid))
    .bind(("serverName", record.server_display_name))
    .bind(("userName", record.user_display_name))
    .bind(("clid", record.client_id.map(i64::from)))
    .bind(("expires", record.expires_at))
    .bind(("consumed", record.consumed))
    .await?
    .check()?;
    Ok(())
}

async fn get_nonce(
    db: &Database,
    nonce_hash: &str,
    allow_consumed: bool,
) -> Result<Option<StoredPairingNonce>> {
    let mut resp = db
        .query(
            "SELECT nonceHash, tsServerUid, tsUserUid, serverDisplayName, userDisplayName,
                    clientId, expiresAt, consumed
             FROM grok_pairing_nonce WHERE nonceHash = $hash LIMIT 1;",
        )
        .bind(("hash", nonce_hash.to_string()))
        .await?
        .check()?;
    let row: Option<NonceRow> = resp.take(0)?;
    Ok(row
        .map(nonce_from_row)
        .filter(|n| n.expires_at > Utc::now() && (allow_consumed || !n.consumed)))
}

async fn consume_nonce(db: &Database, nonce_hash: &str) -> Result<Option<StoredPairingNonce>> {
    let Some(live) = get_nonce(db, nonce_hash, false).await? else {
        return Ok(None);
    };
    db.query("UPDATE grok_pairing_nonce SET consumed = true WHERE nonceHash = $hash AND consumed = false;")
        .bind(("hash", nonce_hash.to_string()))
        .await?
        .check()?;
    Ok(Some(live))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{connect_in_memory, migrations};
    use ts6_grok_core::BindingStore;

    async fn store() -> SurrealBindingStore {
        let db = connect_in_memory().await.unwrap();
        migrations::run(&db).await.unwrap();
        SurrealBindingStore::new(db)
    }

    #[tokio::test]
    async fn surreal_store_isolates_user_bindings() {
        let store = store().await;
        store
            .put_user_binding(StoredUserBinding {
                ts_server_uid: "srv-a".into(),
                ts_user_uid: "user-a".into(),
                webhook_url: "https://hooks.example/a".into(),
                webhook_secret_enc: "grokenc:aa:bb".into(),
                bot_aliases: vec!["chief".into()],
                shared_allowlist: vec![],
                voice_wake_enabled: true,
                vision_opt_in_allowed: false,
                last_verified_at: Some(Utc::now()),
            })
            .await
            .unwrap();
        assert!(
            store
                .get_user_binding("srv-a", "user-a")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_user_binding("srv-a", "user-b")
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.delete_user_binding("srv-a", "user-a").await.unwrap());
    }
}
