//! Shared error types for grok-core.

use thiserror::Error;

/// Failure on the voice/chat transport boundary.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VoiceChatError {
    #[error("voice chat transport is not connected")]
    NotConnected,
    #[error("voice chat transport failed: {0}")]
    Transport(String),
    #[error("unknown client id {0}")]
    UnknownClient(u16),
}

/// Failure on the admin/control transport boundary.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AdminControlError {
    #[error("no online client matches ts_user_uid")]
    UnknownUser,
    #[error("temp-ban duration {0}s is outside the allowed cap")]
    BanDurationRejected(u64),
    #[error("admin control failed: {0}")]
    Transport(String),
}

/// AES-256-GCM seal/open failures. Messages never include key material
/// or plaintext secrets.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CryptoError {
    #[error("master key is missing or unusable")]
    BadMasterKey,
    #[error("encryption failed")]
    Encrypt,
    #[error("decryption failed (bad key, corrupt data, or tampered ciphertext)")]
    Decrypt,
    #[error("malformed storage envelope")]
    BadEnvelope,
}

/// Persistence failures for the binding store.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("binding store failed: {0}")]
    Backend(String),
}

/// UID isolation / routing rejection.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum IsolationError {
    #[error("caller ts_user_uid is not allowed to invoke this Grok Bot")]
    NotAllowlisted,
    #[error("caller ts_server_uid does not match the binding")]
    ServerMismatch,
    #[error("inbound event is missing a cryptographic ts_user_uid")]
    MissingUid,
}

/// Pairing flow failures. Messages never echo webhook secrets.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PairingError {
    #[error("pairing nonce is unknown, expired, or already used")]
    InvalidNonce,
    #[error("webhook verification ping failed")]
    PingFailed,
    #[error("webhook URL rejected")]
    UrlRejected,
    #[error("TeamSpeak chat must not carry webhook secrets")]
    SecretInChat,
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Signed webhook / callback failures.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WebhookError {
    #[error("webhook URL rejected by SSRF gate")]
    Ssrf,
    #[error("webhook request failed")]
    Transport,
    #[error("webhook receiver did not return 200 OK")]
    NotOk,
    #[error("callback signature is missing or invalid")]
    BadSignature,
    #[error("callback request_id is unknown or already consumed")]
    UnknownRequest,
    #[error("callback reply target is no longer available")]
    ReplyTargetGone,
}
