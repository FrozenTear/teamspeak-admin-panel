//! Persistence trait for encrypted Grok Bot bindings and pairing nonces.
//!
//! `ts6-manager-server` backs this with SurrealKV. A standalone bridge can
//! use SQLite later. Records store ciphertext, never raw webhook secrets.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use crate::error::StoreError;

/// User-level binding keyed by `(ts_server_uid, ts_user_uid)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUserBinding {
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub webhook_url: String,
    /// AES-256-GCM envelope. Never a raw secret.
    pub webhook_secret_enc: String,
    pub bot_aliases: Vec<String>,
    pub shared_allowlist: Vec<String>,
    pub voice_wake_enabled: bool,
    pub vision_opt_in_allowed: bool,
    pub last_verified_at: Option<DateTime<Utc>>,
}

/// Server-level binding keyed by `ts_server_uid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredServerBinding {
    pub ts_server_uid: String,
    pub webhook_url: String,
    pub webhook_secret_enc: String,
    pub last_verified_at: Option<DateTime<Utc>>,
}

/// Pairing nonce row. `nonce_hash` is SHA-256 hex of the raw nonce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPairingNonce {
    pub nonce_hash: String,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub server_display_name: Option<String>,
    pub user_display_name: Option<String>,
    pub client_id: Option<u16>,
    pub expires_at: DateTime<Utc>,
    pub consumed: bool,
}

/// Async persistence for bindings and pairing nonces.
#[async_trait]
pub trait BindingStore: Send + Sync {
    async fn put_user_binding(&self, record: StoredUserBinding) -> Result<(), StoreError>;
    async fn get_user_binding(
        &self,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<Option<StoredUserBinding>, StoreError>;
    async fn delete_user_binding(
        &self,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<bool, StoreError>;
    async fn list_user_bindings(&self) -> Result<Vec<StoredUserBinding>, StoreError>;

    async fn put_server_binding(&self, record: StoredServerBinding) -> Result<(), StoreError>;
    async fn get_server_binding(
        &self,
        ts_server_uid: &str,
    ) -> Result<Option<StoredServerBinding>, StoreError>;
    async fn delete_server_binding(&self, ts_server_uid: &str) -> Result<bool, StoreError>;
    async fn list_server_bindings(&self) -> Result<Vec<StoredServerBinding>, StoreError>;

    async fn put_pairing_nonce(&self, record: StoredPairingNonce) -> Result<(), StoreError>;
    /// Lookup without consuming. Expired rows are treated as absent.
    async fn get_pairing_nonce(
        &self,
        nonce_hash: &str,
    ) -> Result<Option<StoredPairingNonce>, StoreError>;
    /// Single-use consume. Returns the row only if it was live and unused.
    async fn consume_pairing_nonce(
        &self,
        nonce_hash: &str,
    ) -> Result<Option<StoredPairingNonce>, StoreError>;
}

/// In-memory store for unit tests and a future ephemeral bridge mode.
#[derive(Default)]
pub struct MemoryBindingStore {
    inner: Mutex<MemoryInner>,
}

#[derive(Default)]
struct MemoryInner {
    users: HashMap<(String, String), StoredUserBinding>,
    servers: HashMap<String, StoredServerBinding>,
    nonces: HashMap<String, StoredPairingNonce>,
}

impl MemoryBindingStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn user_key(server: &str, user: &str) -> (String, String) {
    (server.to_string(), user.to_string())
}

#[async_trait]
impl BindingStore for MemoryBindingStore {
    async fn put_user_binding(&self, record: StoredUserBinding) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().await;
        inner
            .users
            .insert(user_key(&record.ts_server_uid, &record.ts_user_uid), record);
        Ok(())
    }

    async fn get_user_binding(
        &self,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<Option<StoredUserBinding>, StoreError> {
        let inner = self.inner.lock().await;
        Ok(inner
            .users
            .get(&user_key(ts_server_uid, ts_user_uid))
            .cloned())
    }

    async fn delete_user_binding(
        &self,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().await;
        Ok(inner
            .users
            .remove(&user_key(ts_server_uid, ts_user_uid))
            .is_some())
    }

    async fn list_user_bindings(&self) -> Result<Vec<StoredUserBinding>, StoreError> {
        let inner = self.inner.lock().await;
        Ok(inner.users.values().cloned().collect())
    }

    async fn put_server_binding(&self, record: StoredServerBinding) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().await;
        inner.servers.insert(record.ts_server_uid.clone(), record);
        Ok(())
    }

    async fn get_server_binding(
        &self,
        ts_server_uid: &str,
    ) -> Result<Option<StoredServerBinding>, StoreError> {
        let inner = self.inner.lock().await;
        Ok(inner.servers.get(ts_server_uid).cloned())
    }

    async fn delete_server_binding(&self, ts_server_uid: &str) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().await;
        Ok(inner.servers.remove(ts_server_uid).is_some())
    }

    async fn list_server_bindings(&self) -> Result<Vec<StoredServerBinding>, StoreError> {
        let inner = self.inner.lock().await;
        Ok(inner.servers.values().cloned().collect())
    }

    async fn put_pairing_nonce(&self, record: StoredPairingNonce) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().await;
        inner.nonces.insert(record.nonce_hash.clone(), record);
        Ok(())
    }

    async fn get_pairing_nonce(
        &self,
        nonce_hash: &str,
    ) -> Result<Option<StoredPairingNonce>, StoreError> {
        let inner = self.inner.lock().await;
        Ok(inner.nonces.get(nonce_hash).cloned().filter(live_nonce))
    }

    async fn consume_pairing_nonce(
        &self,
        nonce_hash: &str,
    ) -> Result<Option<StoredPairingNonce>, StoreError> {
        let mut inner = self.inner.lock().await;
        let Some(row) = inner.nonces.get_mut(nonce_hash) else {
            return Ok(None);
        };
        if !live_nonce(row) {
            return Ok(None);
        }
        row.consumed = true;
        Ok(Some(row.clone()))
    }
}

fn live_nonce(row: &StoredPairingNonce) -> bool {
    !row.consumed && row.expires_at > Utc::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn sample_user(server: &str, user: &str) -> StoredUserBinding {
        StoredUserBinding {
            ts_server_uid: server.into(),
            ts_user_uid: user.into(),
            webhook_url: "https://hooks.example/a".into(),
            webhook_secret_enc: "grokenc:00:00".into(),
            bot_aliases: vec![],
            shared_allowlist: vec![],
            voice_wake_enabled: false,
            vision_opt_in_allowed: false,
            last_verified_at: None,
        }
    }

    #[tokio::test]
    async fn user_bindings_are_isolated_by_server_and_user_uid() {
        let store = MemoryBindingStore::new();
        store
            .put_user_binding(sample_user("srv-a", "user-a"))
            .await
            .unwrap();
        store
            .put_user_binding(sample_user("srv-a", "user-b"))
            .await
            .unwrap();
        store
            .put_user_binding(sample_user("srv-b", "user-a"))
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
                .get_user_binding("srv-a", "user-c")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(store.list_user_bindings().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn pairing_nonce_is_single_use() {
        let store = MemoryBindingStore::new();
        store
            .put_pairing_nonce(StoredPairingNonce {
                nonce_hash: "abc".into(),
                ts_server_uid: "srv".into(),
                ts_user_uid: "user".into(),
                server_display_name: None,
                user_display_name: None,
                client_id: Some(7),
                expires_at: Utc::now() + Duration::minutes(10),
                consumed: false,
            })
            .await
            .unwrap();
        assert!(store.get_pairing_nonce("abc").await.unwrap().is_some());
        assert!(store.consume_pairing_nonce("abc").await.unwrap().is_some());
        assert!(store.get_pairing_nonce("abc").await.unwrap().is_none());
        assert!(store.consume_pairing_nonce("abc").await.unwrap().is_none());
    }
}
