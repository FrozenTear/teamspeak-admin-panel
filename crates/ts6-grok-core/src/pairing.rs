//! `!link` one-time pairing flow.
//!
//! The bot DMs `{public_base_url}/pair/{nonce}`. The nonce is bound to
//! `(ts_server_uid, ts_user_uid)`, lives 10 minutes, and is single-use.
//! The pairing page POSTs `webhook_url` + `webhook_secret`. The core
//! sends a signed verification ping and persists the binding only after
//! HTTP 200. Secrets are never accepted or echoed in TeamSpeak chat.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::RngCore;

use crate::crypto::{BindingCipher, sha256_hex};
use crate::error::PairingError;
use crate::store::{BindingStore, StoredPairingNonce, StoredUserBinding};
use crate::webhook::WebhookClient;

/// Pairing nonce lifetime.
pub const PAIRING_TTL: Duration = Duration::from_secs(10 * 60);

/// Result of a successful `!link` start. `dm_text` is safe to send in
/// TeamSpeak: it contains the pairing URL and never a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingStart {
    pub nonce: String,
    pub pairing_url: String,
    pub dm_text: String,
    pub expires_at: DateTime<Utc>,
}

/// Display info returned by a nonce peek (GET pairing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPeek {
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub server_display_name: Option<String>,
    pub user_display_name: Option<String>,
    pub client_id: Option<u16>,
    pub expires_at: DateTime<Utc>,
}

/// Result of a successful pairing POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingComplete {
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub alias: Option<String>,
    pub client_id: Option<u16>,
    pub confirm_dm: &'static str,
}

/// Format `{public_base_url}/pair/{nonce}`.
pub fn pairing_url(public_base_url: &str, nonce: &str) -> String {
    format!("{}/pair/{}", public_base_url.trim_end_matches('/'), nonce)
}

/// True when a TeamSpeak chat line looks like an attempt to paste a
/// webhook secret or a raw `!link` with extra credentials.
pub fn chat_contains_secret_material(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("webhook_secret")
        || lower.contains("webhook-secret")
        || lower.contains("webhooksecret")
    {
        return true;
    }
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("!link") {
        let rest = rest.trim();
        if !rest.is_empty() {
            return true;
        }
    }
    false
}

/// True when the DM is a bare `!link` command.
pub fn is_link_command(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("!link")
}

fn new_nonce() -> String {
    let mut bytes = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Start pairing for a cryptographic `(ts_server_uid, ts_user_uid)`.
pub async fn start_pairing(
    store: &dyn BindingStore,
    public_base_url: &str,
    ts_server_uid: &str,
    ts_user_uid: &str,
    server_display_name: Option<String>,
    user_display_name: Option<String>,
    client_id: Option<u16>,
) -> Result<PairingStart, PairingError> {
    let nonce = new_nonce();
    let expires_at = Utc::now()
        + chrono::Duration::from_std(PAIRING_TTL).unwrap_or_else(|_| chrono::Duration::minutes(10));
    store
        .put_pairing_nonce(StoredPairingNonce {
            nonce_hash: sha256_hex(&nonce),
            ts_server_uid: ts_server_uid.to_string(),
            ts_user_uid: ts_user_uid.to_string(),
            server_display_name,
            user_display_name,
            client_id,
            expires_at,
            consumed: false,
        })
        .await?;
    let pairing_url = pairing_url(public_base_url, &nonce);
    let dm_text = format!(
        "Open this one-time link within 10 minutes to connect your Grok Bot: {pairing_url}"
    );
    Ok(PairingStart {
        nonce,
        pairing_url,
        dm_text,
        expires_at,
    })
}

/// Validate a nonce without consuming it.
pub async fn peek_pairing(
    store: &dyn BindingStore,
    nonce: &str,
) -> Result<PairingPeek, PairingError> {
    let row = store
        .get_pairing_nonce(&sha256_hex(nonce))
        .await?
        .ok_or(PairingError::InvalidNonce)?;
    Ok(PairingPeek {
        ts_server_uid: row.ts_server_uid,
        ts_user_uid: row.ts_user_uid,
        server_display_name: row.server_display_name,
        user_display_name: row.user_display_name,
        client_id: row.client_id,
        expires_at: row.expires_at,
    })
}

/// Verify the webhook, encrypt the secret, persist the binding, consume
/// the nonce. On ping failure the nonce stays live until TTL.
pub async fn complete_pairing(
    store: &dyn BindingStore,
    cipher: &BindingCipher,
    webhook: &WebhookClient,
    nonce: &str,
    webhook_url: &str,
    webhook_secret: &str,
    alias: Option<String>,
) -> Result<PairingComplete, PairingError> {
    let peek = peek_pairing(store, nonce).await?;
    webhook
        .verify_ping(
            webhook_url,
            webhook_secret,
            &peek.ts_server_uid,
            &peek.ts_user_uid,
        )
        .await
        .map_err(|_| PairingError::PingFailed)?;

    let consumed = store
        .consume_pairing_nonce(&sha256_hex(nonce))
        .await?
        .ok_or(PairingError::InvalidNonce)?;

    let secret_enc = cipher.seal(webhook_secret)?;
    let aliases = alias
        .as_ref()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .into_iter()
        .collect::<Vec<_>>();

    store
        .put_user_binding(StoredUserBinding {
            ts_server_uid: consumed.ts_server_uid.clone(),
            ts_user_uid: consumed.ts_user_uid.clone(),
            webhook_url: webhook_url.to_string(),
            webhook_secret_enc: secret_enc,
            bot_aliases: aliases,
            shared_allowlist: Vec::new(),
            voice_wake_enabled: false,
            vision_opt_in_allowed: false,
            last_verified_at: Some(Utc::now()),
        })
        .await?;

    Ok(PairingComplete {
        ts_server_uid: consumed.ts_server_uid,
        ts_user_uid: consumed.ts_user_uid,
        alias: alias.filter(|a| !a.trim().is_empty()),
        client_id: consumed.client_id,
        confirm_dm: "Linked.",
    })
}

/// Decrypt a stored webhook secret. Callers must not log the result.
pub fn open_webhook_secret(
    cipher: &BindingCipher,
    binding: &StoredUserBinding,
) -> Result<String, PairingError> {
    cipher
        .open(&binding.webhook_secret_enc)
        .map_err(PairingError::from)
}

/// Shared pairing service used by HTTP handlers.
#[derive(Clone)]
pub struct PairingService {
    pub store: Arc<dyn BindingStore>,
    pub cipher: Arc<BindingCipher>,
    pub webhook: Arc<WebhookClient>,
    pub public_base_url: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryBindingStore;
    use crate::webhook::MockWebhookPoster;

    fn service(poster: MockWebhookPoster) -> (PairingService, Arc<MemoryBindingStore>) {
        let store = Arc::new(MemoryBindingStore::new());
        let cipher = Arc::new(BindingCipher::from_master_key([3u8; 32]));
        let webhook = Arc::new(WebhookClient::new(Arc::new(poster)));
        let svc = PairingService {
            store: store.clone(),
            cipher,
            webhook,
            public_base_url: "https://panel.example".into(),
        };
        (svc, store)
    }

    #[test]
    fn pairing_url_matches_frontend_route() {
        assert_eq!(
            pairing_url("https://panel.example/", "abc123"),
            "https://panel.example/pair/abc123"
        );
    }

    #[test]
    fn bare_link_is_accepted_and_secret_paste_is_rejected() {
        assert!(is_link_command("!link"));
        assert!(is_link_command("  !LINK  "));
        assert!(!chat_contains_secret_material("!link"));
        assert!(chat_contains_secret_material("!link https://hooks.example"));
        assert!(chat_contains_secret_material("webhook_secret=abcd"));
    }

    #[tokio::test]
    async fn start_peek_does_not_consume_nonce() {
        let (svc, store) = service(MockWebhookPoster::ok());
        let start = start_pairing(
            store.as_ref(),
            &svc.public_base_url,
            "srv",
            "user-a",
            Some("My Server".into()),
            Some("Alice".into()),
            Some(4),
        )
        .await
        .unwrap();
        assert!(
            start
                .pairing_url
                .ends_with(&format!("/pair/{}", start.nonce))
        );
        assert!(!start.dm_text.contains("secret"));
        let peek = peek_pairing(store.as_ref(), &start.nonce).await.unwrap();
        assert_eq!(peek.ts_user_uid, "user-a");
        assert_eq!(peek.user_display_name.as_deref(), Some("Alice"));
        peek_pairing(store.as_ref(), &start.nonce).await.unwrap();
    }

    #[tokio::test]
    async fn complete_pairing_requires_signed_ping_200_and_is_one_time() {
        let (svc, store) = service(MockWebhookPoster::ok());
        let start = start_pairing(
            store.as_ref(),
            &svc.public_base_url,
            "srv",
            "user-a",
            None,
            None,
            Some(4),
        )
        .await
        .unwrap();
        let done = complete_pairing(
            store.as_ref(),
            svc.cipher.as_ref(),
            svc.webhook.as_ref(),
            &start.nonce,
            "https://hooks.example/grok",
            "hmac-material",
            Some("chief".into()),
        )
        .await
        .unwrap();
        assert_eq!(done.confirm_dm, "Linked.");
        let saved = store
            .get_user_binding("srv", "user-a")
            .await
            .unwrap()
            .unwrap();
        assert!(saved.webhook_secret_enc.starts_with("grokenc:"));
        assert_ne!(saved.webhook_secret_enc, "hmac-material");
        assert_eq!(
            svc.cipher.open(&saved.webhook_secret_enc).unwrap(),
            "hmac-material"
        );
        let err = complete_pairing(
            store.as_ref(),
            svc.cipher.as_ref(),
            svc.webhook.as_ref(),
            &start.nonce,
            "https://hooks.example/grok",
            "hmac-material",
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err, PairingError::InvalidNonce);
    }

    #[tokio::test]
    async fn failed_ping_does_not_persist_or_consume() {
        let (svc, store) = service(MockWebhookPoster::with_status(503));
        let start = start_pairing(
            store.as_ref(),
            &svc.public_base_url,
            "srv",
            "user-a",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let err = complete_pairing(
            store.as_ref(),
            svc.cipher.as_ref(),
            svc.webhook.as_ref(),
            &start.nonce,
            "https://hooks.example/grok",
            "hmac-material",
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err, PairingError::PingFailed);
        assert!(
            store
                .get_user_binding("srv", "user-a")
                .await
                .unwrap()
                .is_none()
        );
        peek_pairing(store.as_ref(), &start.nonce).await.unwrap();
    }

    #[tokio::test]
    async fn expired_nonce_is_rejected() {
        let store = MemoryBindingStore::new();
        store
            .put_pairing_nonce(StoredPairingNonce {
                nonce_hash: sha256_hex("expired-nonce"),
                ts_server_uid: "srv".into(),
                ts_user_uid: "user-a".into(),
                server_display_name: None,
                user_display_name: None,
                client_id: None,
                expires_at: Utc::now() - chrono::Duration::seconds(1),
                consumed: false,
            })
            .await
            .unwrap();
        let err = peek_pairing(&store, "expired-nonce").await.unwrap_err();
        assert_eq!(err, PairingError::InvalidNonce);
    }
}
