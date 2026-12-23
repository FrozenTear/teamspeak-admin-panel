//! Embeddable TS6 Grok Bot core.
//!
//! This crate has no dependency on `dioxus`, `dioxus-server`, `tsclientlib`,
//! or `moq-native`. `crates/voice` can implement [`VoiceChatTransport`].
//! `crates/ts6-manager-server` and a future `crates/ts6-grok-bridge` can
//! both embed the pairing, isolation, webhook, and store layers.

pub mod admin;
pub mod crypto;
pub mod error;
pub mod ids;
pub mod isolation;
pub mod pairing;
pub mod store;
pub mod voice;
pub mod webhook;

pub use admin::{
    AdminControlTransport, AuditEntry, GroupMembership, MAX_TEMP_BAN_SECS, PermissionGrant,
    cap_temp_ban,
};
pub use crypto::BindingCipher;
pub use error::{
    AdminControlError, CryptoError, IsolationError, PairingError, StoreError, VoiceChatError,
    WebhookError,
};
pub use isolation::authorize_invoke;
pub use pairing::{
    PAIRING_TTL, PairingComplete, PairingPeek, PairingService, PairingStart,
    chat_contains_secret_material, complete_pairing, is_link_command, pairing_url, peek_pairing,
    start_pairing,
};
pub use store::{
    BindingStore, MemoryBindingStore, StoredPairingNonce, StoredServerBinding, StoredUserBinding,
};
pub use voice::{
    ClientId, InboundOpusFrame, OutboundOpusFrame, VoiceAudioStream, VoiceChatEvent,
    VoiceChatTransport,
};
pub use webhook::{
    CallbackPayload, MockWebhookPoster, OutboundPayload, PendingRequest, ReplyTarget,
    SIGNATURE_HEADER, SsrfWebhookPoster, TIMESTAMP_HEADER, WebhookClient, WebhookPoster,
    handle_callback, sign_body, verify_signature,
};
