//! Wire-format types for the Grok Bot pairing and operator status HTTP surface.
//!
//! WASM-clean: no tokio, reqwest, or server-only crates. The Dioxus client
//! imports these via `ts6_manager_shared::grok`. Secrets never appear on
//! status or pairing-view responses.
//!
//! Pairing page route (frontend, outside AppShell, no panel login):
//! `{publicBaseUrl}/pair/{nonce}`. The nonce is the sole credential.
//!
//! JSON field names are camelCase.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// `GET /api/grok/pair/{nonce}` success body. Does not consume the nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingView {
    pub nonce: String,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub server_display_name: Option<String>,
    pub user_display_name: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// `POST /api/grok/pair/{nonce}` request body.
///
/// `webhookSecret` is accepted only on this HTTPS form. It is never echoed
/// in the response and never accepted from TeamSpeak chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingSubmitRequest {
    pub webhook_url: String,
    pub webhook_secret: String,
    #[serde(default)]
    pub alias: Option<String>,
}

/// `POST /api/grok/pair/{nonce}` success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingSubmitResponse {
    pub status: String,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub alias: Option<String>,
}

/// Shared error envelope for pairing and Grok operator routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokErrorResponse {
    pub error: String,
}

/// Voice / admin transport health reported by `GET /api/grok/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokTransportHealth {
    /// `unwired` until TS6 Voice implements `VoiceChatTransport`.
    pub voice_chat: String,
    /// `ready` when the admin-control adapter is constructed.
    pub admin_control: String,
}

/// One user-level binding as shown to an authenticated operator.
/// Never includes `webhookSecret` or ciphertext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokBindingStatus {
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub aliases: Vec<String>,
    pub last_verified_at: Option<DateTime<Utc>>,
    pub voice_wake_enabled: bool,
    pub vision_opt_in_allowed: bool,
}

/// One server-level binding as shown to an authenticated operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokServerBindingStatus {
    pub ts_server_uid: String,
    pub last_verified_at: Option<DateTime<Utc>>,
}

/// `GET /api/grok/status` success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokStatusResponse {
    pub transport: GrokTransportHealth,
    pub bindings: Vec<GrokBindingStatus>,
    pub server_bindings: Vec<GrokServerBindingStatus>,
}

/// `DELETE /api/grok/bindings` query string. UIDs are base64 and may
/// contain `+`, `/`, and `=`, so they travel as query parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokUnbindQuery {
    pub ts_server_uid: String,
    pub ts_user_uid: String,
}

/// `DELETE /api/grok/bindings` success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokUnbindResponse {
    pub unbound: bool,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
}

/// `POST /api/grok/callback` request body from a user's Grok Bot.
/// Field names are snake_case to match the outbound webhook payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokCallbackRequest {
    pub request_id: String,
    pub text: String,
}

/// `POST /api/grok/callback` success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrokCallbackResponse {
    pub routed: bool,
    pub request_id: String,
}

/// Signed outbound webhook JSON posted to a user's Grok Bot endpoint.
/// Documented here so Panel UI and Voice can share the same field names
/// if they ever surface a debug view. The live POST is owned by grok-core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokWebhookPayload {
    pub request_id: String,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub channel_id: Option<i64>,
    pub modality: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_callback_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_submit_request_uses_camel_case() {
        let req = PairingSubmitRequest {
            webhook_url: "https://hooks.example/grok".into(),
            webhook_secret: "test-hmac-key".into(),
            alias: Some("chief".into()),
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["webhookUrl"], "https://hooks.example/grok");
        assert_eq!(v["webhookSecret"], "test-hmac-key");
        assert_eq!(v["alias"], "chief");
        assert!(v.get("webhook_url").is_none());
    }

    #[test]
    fn status_response_never_has_secret_fields() {
        let body = GrokStatusResponse {
            transport: GrokTransportHealth {
                voice_chat: "unwired".into(),
                admin_control: "ready".into(),
            },
            bindings: vec![GrokBindingStatus {
                ts_server_uid: "server-uid".into(),
                ts_user_uid: "user-uid".into(),
                aliases: vec!["chief".into()],
                last_verified_at: None,
                voice_wake_enabled: false,
                vision_opt_in_allowed: false,
            }],
            server_bindings: vec![],
        };
        let json = serde_json::to_string(&body).unwrap();
        assert!(!json.contains("webhookSecret"));
        assert!(!json.contains("webhook_secret"));
        assert!(json.contains("voiceWakeEnabled"));
        assert!(json.contains("visionOptInAllowed"));
        assert!(json.contains("lastVerifiedAt"));
    }
}
