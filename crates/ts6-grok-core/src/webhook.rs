//! Signed Grok Bot webhook client and callback correlation.
//!
//! Outbound JSON is HMAC-SHA256 signed. The HTTP poster pins the SSRF
//! resolved IP, disables redirects, and ignores process proxy env.
//! Callbacks are keyed by `request_id` and route replies only to the
//! originating DM or channel.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::sync::Mutex;
use ts6_ssrf::{Resolver, is_url_allowed};

use crate::error::WebhookError;
use crate::voice::{ClientId, VoiceChatTransport};

type HmacSha256 = Hmac<Sha256>;

/// Signature header: `sha256=<hex>`.
pub const SIGNATURE_HEADER: &str = "X-Grok-Signature";
/// Unix-seconds timestamp header included in the signed material.
pub const TIMESTAMP_HEADER: &str = "X-Grok-Timestamp";
/// Request id header, also present in the JSON body.
pub const REQUEST_ID_HEADER: &str = "X-Grok-Request-Id";

const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Where a correlated reply must be delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyTarget {
    Dm { client_id: ClientId },
    Channel { channel_id: i64 },
}

/// In-flight request waiting for an async Grok Bot callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRequest {
    pub request_id: String,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub owner_ts_user_uid: String,
    pub reply_target: ReplyTarget,
}

/// Outbound webhook JSON. Field names are snake_case on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundPayload {
    pub request_id: String,
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub channel_id: Option<i64>,
    pub modality: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_callback_url: Option<String>,
}

/// Callback JSON from the user's Grok Bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallbackPayload {
    pub request_id: String,
    pub text: String,
}

/// HTTP POST abstraction so tests can stub the network.
#[async_trait]
pub trait WebhookPoster: Send + Sync {
    async fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<u16, WebhookError>;
}

/// Production poster: SSRF gate, IP pin, no redirects, no proxy.
pub struct SsrfWebhookPoster {
    resolver: Arc<dyn Resolver>,
}

impl SsrfWebhookPoster {
    pub fn new(resolver: Arc<dyn Resolver>) -> Self {
        Self { resolver }
    }
}

#[async_trait]
impl WebhookPoster for SsrfWebhookPoster {
    async fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<u16, WebhookError> {
        let target = is_url_allowed(url, self.resolver.as_ref())
            .await
            .map_err(|_| WebhookError::Ssrf)?;
        let Some(ip) = target.resolved_ip else {
            return Err(WebhookError::Ssrf);
        };

        let client = reqwest::Client::builder()
            .timeout(WEBHOOK_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve_to_addrs(&target.host, &[SocketAddr::new(ip, target.port)])
            .build()
            .map_err(|_| WebhookError::Transport)?;

        let mut request = client
            .post(target.url)
            .header("content-type", "application/json")
            .body(body.to_vec());
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().await.map_err(|_| WebhookError::Transport)?;
        Ok(response.status().as_u16())
    }
}

/// HMAC-SHA256 hex over `{timestamp}.{body}`.
pub fn sign_body(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC-SHA256 accepts any key length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time signature check. Accepts `sha256=<hex>` or bare hex.
pub fn verify_signature(secret: &str, timestamp: &str, body: &[u8], presented: &str) -> bool {
    let expected = sign_body(secret, timestamp, body);
    let presented = presented
        .strip_prefix("sha256=")
        .unwrap_or(presented)
        .trim();
    if presented.len() != expected.len() {
        return false;
    }
    subtle::ConstantTimeEq::ct_eq(presented.as_bytes(), expected.as_bytes()).into()
}

/// Signed webhook client plus pending-request table.
pub struct WebhookClient {
    poster: Arc<dyn WebhookPoster>,
    pending: Mutex<HashMap<String, PendingRequest>>,
}

impl WebhookClient {
    pub fn new(poster: Arc<dyn WebhookPoster>) -> Self {
        Self {
            poster,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// POST a signed payload. Records `pending` only after HTTP 200.
    pub async fn dispatch(
        &self,
        url: &str,
        secret: &str,
        payload: &OutboundPayload,
        pending: PendingRequest,
    ) -> Result<(), WebhookError> {
        let body = serde_json::to_vec(payload).map_err(|_| WebhookError::Transport)?;
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let signature = sign_body(secret, &timestamp, &body);
        let headers = vec![
            (SIGNATURE_HEADER.to_string(), format!("sha256={signature}")),
            (TIMESTAMP_HEADER.to_string(), timestamp),
            (REQUEST_ID_HEADER.to_string(), payload.request_id.clone()),
        ];
        let status = self.poster.post(url, &headers, &body).await?;
        if status != 200 {
            return Err(WebhookError::NotOk);
        }
        self.pending
            .lock()
            .await
            .insert(pending.request_id.clone(), pending);
        Ok(())
    }

    /// Signed verification ping used by pairing. Does not record pending.
    pub async fn verify_ping(
        &self,
        url: &str,
        secret: &str,
        ts_server_uid: &str,
        ts_user_uid: &str,
    ) -> Result<(), WebhookError> {
        let payload = OutboundPayload {
            request_id: uuid_like(),
            ts_server_uid: ts_server_uid.to_string(),
            ts_user_uid: ts_user_uid.to_string(),
            channel_id: None,
            modality: "verify".into(),
            text: "ping".into(),
            reply_callback_url: None,
        };
        let body = serde_json::to_vec(&payload).map_err(|_| WebhookError::Transport)?;
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let signature = sign_body(secret, &timestamp, &body);
        let headers = vec![
            (SIGNATURE_HEADER.to_string(), format!("sha256={signature}")),
            (TIMESTAMP_HEADER.to_string(), timestamp),
            (REQUEST_ID_HEADER.to_string(), payload.request_id.clone()),
        ];
        let status = self.poster.post(url, &headers, &body).await?;
        if status != 200 {
            return Err(WebhookError::NotOk);
        }
        Ok(())
    }

    pub async fn take_pending(&self, request_id: &str) -> Option<PendingRequest> {
        self.pending.lock().await.remove(request_id)
    }

    pub async fn peek_pending(&self, request_id: &str) -> Option<PendingRequest> {
        self.pending.lock().await.get(request_id).cloned()
    }
}

/// Authenticate a callback and route the reply exclusively to the
/// originating DM or channel.
pub async fn handle_callback(
    client: &WebhookClient,
    secret: &str,
    timestamp: &str,
    signature: &str,
    raw_body: &[u8],
    transport: Option<&dyn VoiceChatTransport>,
) -> Result<PendingRequest, WebhookError> {
    if !verify_signature(secret, timestamp, raw_body, signature) {
        return Err(WebhookError::BadSignature);
    }
    let payload: CallbackPayload =
        serde_json::from_slice(raw_body).map_err(|_| WebhookError::UnknownRequest)?;
    let pending = client
        .take_pending(&payload.request_id)
        .await
        .ok_or(WebhookError::UnknownRequest)?;

    if let Some(voice) = transport {
        match pending.reply_target {
            ReplyTarget::Dm { client_id } => {
                voice
                    .send_dm(client_id, &payload.text)
                    .await
                    .map_err(|_| WebhookError::ReplyTargetGone)?;
            }
            ReplyTarget::Channel { channel_id } => {
                voice
                    .send_channel_message(channel_id, &payload.text)
                    .await
                    .map_err(|_| WebhookError::ReplyTargetGone)?;
            }
        }
    }
    Ok(pending)
}

fn uuid_like() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// In-memory poster for tests.
#[derive(Default)]
pub struct MockWebhookPoster {
    pub status: Mutex<u16>,
    pub last_url: Mutex<Option<String>>,
    pub last_headers: Mutex<Vec<(String, String)>>,
    pub last_body: Mutex<Vec<u8>>,
    pub reject_url: Mutex<Option<String>>,
}

impl MockWebhookPoster {
    pub fn ok() -> Self {
        Self {
            status: Mutex::new(200),
            ..Self::default()
        }
    }

    pub fn with_status(status: u16) -> Self {
        Self {
            status: Mutex::new(status),
            ..Self::default()
        }
    }
}

#[async_trait]
impl WebhookPoster for MockWebhookPoster {
    async fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<u16, WebhookError> {
        if let Some(rejected) = self.reject_url.lock().await.as_ref()
            && url == rejected
        {
            return Err(WebhookError::Ssrf);
        }
        *self.last_url.lock().await = Some(url.to_string());
        *self.last_headers.lock().await = headers.to_vec();
        *self.last_body.lock().await = body.to_vec();
        Ok(*self.status.lock().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::VoiceChatError;
    use crate::voice::VoiceChatEvent;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::broadcast;

    struct RecordingVoice {
        tx: broadcast::Sender<VoiceChatEvent>,
        dms: StdMutex<Vec<(ClientId, String)>>,
        channels: StdMutex<Vec<(i64, String)>>,
    }

    impl RecordingVoice {
        fn new() -> Self {
            let (tx, _) = broadcast::channel(8);
            Self {
                tx,
                dms: StdMutex::new(Vec::new()),
                channels: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl VoiceChatTransport for RecordingVoice {
        async fn send_dm(&self, client_id: ClientId, text: &str) -> Result<(), VoiceChatError> {
            self.dms.lock().unwrap().push((client_id, text.to_string()));
            Ok(())
        }
        async fn send_poke(
            &self,
            _client_id: ClientId,
            _message: &str,
        ) -> Result<(), VoiceChatError> {
            Ok(())
        }
        async fn send_channel_message(
            &self,
            channel_id: i64,
            text: &str,
        ) -> Result<(), VoiceChatError> {
            self.channels
                .lock()
                .unwrap()
                .push((channel_id, text.to_string()));
            Ok(())
        }
        async fn move_to_channel(&self, _channel_id: i64) -> Result<(), VoiceChatError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<VoiceChatEvent> {
            self.tx.subscribe()
        }
    }

    #[test]
    fn signature_round_trip_and_reject_tamper() {
        let body = br#"{"request_id":"abc"}"#;
        let sig = sign_body("hmac-material", "1700000000", body);
        assert!(verify_signature(
            "hmac-material",
            "1700000000",
            body,
            &format!("sha256={sig}")
        ));
        assert!(!verify_signature(
            "hmac-material",
            "1700000000",
            br#"{"request_id":"zzz"}"#,
            &sig
        ));
        assert!(!verify_signature(
            "other-material",
            "1700000000",
            body,
            &sig
        ));
    }

    #[tokio::test]
    async fn dispatch_records_pending_only_on_200() {
        let poster = Arc::new(MockWebhookPoster::ok());
        let client = WebhookClient::new(poster.clone());
        let payload = OutboundPayload {
            request_id: "req-1".into(),
            ts_server_uid: "srv".into(),
            ts_user_uid: "user-a".into(),
            channel_id: Some(4),
            modality: "dm".into(),
            text: "hello".into(),
            reply_callback_url: Some("https://panel.example/api/grok/callback".into()),
        };
        client
            .dispatch(
                "https://hooks.example/grok",
                "hmac-material",
                &payload,
                PendingRequest {
                    request_id: "req-1".into(),
                    ts_server_uid: "srv".into(),
                    ts_user_uid: "user-a".into(),
                    owner_ts_user_uid: "user-a".into(),
                    reply_target: ReplyTarget::Dm { client_id: 9 },
                },
            )
            .await
            .unwrap();
        let headers = poster.last_headers.lock().await.clone();
        assert!(headers.iter().any(|(k, _)| k == SIGNATURE_HEADER));
        let body = poster.last_body.lock().await.clone();
        let parsed: OutboundPayload = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.request_id, "req-1");
        assert_eq!(parsed.ts_user_uid, "user-a");
        assert!(client.peek_pending("req-1").await.is_some());
    }

    #[tokio::test]
    async fn dispatch_failure_does_not_record_pending() {
        let poster = Arc::new(MockWebhookPoster::with_status(500));
        let client = WebhookClient::new(poster);
        let payload = OutboundPayload {
            request_id: "req-2".into(),
            ts_server_uid: "srv".into(),
            ts_user_uid: "user-a".into(),
            channel_id: None,
            modality: "dm".into(),
            text: "hello".into(),
            reply_callback_url: None,
        };
        let err = client
            .dispatch(
                "https://hooks.example/grok",
                "hmac-material",
                &payload,
                PendingRequest {
                    request_id: "req-2".into(),
                    ts_server_uid: "srv".into(),
                    ts_user_uid: "user-a".into(),
                    owner_ts_user_uid: "user-a".into(),
                    reply_target: ReplyTarget::Dm { client_id: 9 },
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err, WebhookError::NotOk);
        assert!(client.peek_pending("req-2").await.is_none());
    }

    #[tokio::test]
    async fn callback_routes_dm_reply_to_originating_client_only() {
        let poster = Arc::new(MockWebhookPoster::ok());
        let client = WebhookClient::new(poster);
        let payload = OutboundPayload {
            request_id: "req-dm".into(),
            ts_server_uid: "srv".into(),
            ts_user_uid: "user-a".into(),
            channel_id: Some(3),
            modality: "dm".into(),
            text: "ask".into(),
            reply_callback_url: None,
        };
        client
            .dispatch(
                "https://hooks.example/grok",
                "hmac-material",
                &payload,
                PendingRequest {
                    request_id: "req-dm".into(),
                    ts_server_uid: "srv".into(),
                    ts_user_uid: "user-a".into(),
                    owner_ts_user_uid: "user-a".into(),
                    reply_target: ReplyTarget::Dm { client_id: 11 },
                },
            )
            .await
            .unwrap();

        let voice = RecordingVoice::new();
        let body = serde_json::to_vec(&CallbackPayload {
            request_id: "req-dm".into(),
            text: "reply-text".into(),
        })
        .unwrap();
        let ts = "1700000001";
        let sig = sign_body("hmac-material", ts, &body);
        handle_callback(&client, "hmac-material", ts, &sig, &body, Some(&voice))
            .await
            .unwrap();
        assert_eq!(
            voice.dms.lock().unwrap().as_slice(),
            &[(11, "reply-text".into())]
        );
        assert!(voice.channels.lock().unwrap().is_empty());
        assert!(client.peek_pending("req-dm").await.is_none());
    }

    #[tokio::test]
    async fn callback_routes_channel_reply_to_originating_channel_only() {
        let poster = Arc::new(MockWebhookPoster::ok());
        let client = WebhookClient::new(poster);
        let payload = OutboundPayload {
            request_id: "req-ch".into(),
            ts_server_uid: "srv".into(),
            ts_user_uid: "user-a".into(),
            channel_id: Some(8),
            modality: "channel".into(),
            text: "ask".into(),
            reply_callback_url: None,
        };
        client
            .dispatch(
                "https://hooks.example/grok",
                "hmac-material",
                &payload,
                PendingRequest {
                    request_id: "req-ch".into(),
                    ts_server_uid: "srv".into(),
                    ts_user_uid: "user-a".into(),
                    owner_ts_user_uid: "user-a".into(),
                    reply_target: ReplyTarget::Channel { channel_id: 8 },
                },
            )
            .await
            .unwrap();

        let voice = RecordingVoice::new();
        let body = serde_json::to_vec(&CallbackPayload {
            request_id: "req-ch".into(),
            text: "channel-reply".into(),
        })
        .unwrap();
        let ts = "1700000002";
        let sig = sign_body("hmac-material", ts, &body);
        handle_callback(&client, "hmac-material", ts, &sig, &body, Some(&voice))
            .await
            .unwrap();
        assert!(voice.dms.lock().unwrap().is_empty());
        assert_eq!(
            voice.channels.lock().unwrap().as_slice(),
            &[(8, "channel-reply".into())]
        );
    }

    #[tokio::test]
    async fn callback_rejects_bad_signature_without_consuming() {
        let poster = Arc::new(MockWebhookPoster::ok());
        let client = WebhookClient::new(poster);
        client.pending.lock().await.insert(
            "req-x".into(),
            PendingRequest {
                request_id: "req-x".into(),
                ts_server_uid: "srv".into(),
                ts_user_uid: "user-a".into(),
                owner_ts_user_uid: "user-a".into(),
                reply_target: ReplyTarget::Dm { client_id: 1 },
            },
        );
        let body = serde_json::to_vec(&CallbackPayload {
            request_id: "req-x".into(),
            text: "nope".into(),
        })
        .unwrap();
        let err = handle_callback(&client, "hmac-material", "1", "deadbeef", &body, None)
            .await
            .unwrap_err();
        assert_eq!(err, WebhookError::BadSignature);
        assert!(client.peek_pending("req-x").await.is_some());
    }

    #[tokio::test]
    async fn ssrf_poster_rejects_loopback_url() {
        let resolver = Arc::new(ts6_ssrf::MockResolver::new());
        let poster = SsrfWebhookPoster::new(resolver);
        let err = poster
            .post("http://127.0.0.1/hook", &[], b"{}")
            .await
            .unwrap_err();
        assert_eq!(err, WebhookError::Ssrf);
    }
}
