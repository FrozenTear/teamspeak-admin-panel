//! HTTP tests for pairing, status, unbind, and callback correlation.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tokio::sync::Mutex;
use tower::ServiceExt;
use ts6_grok_core::{
    OutboundPayload, PendingRequest, ReplyTarget, SIGNATURE_HEADER, StoredUserBinding,
    TIMESTAMP_HEADER, start_pairing,
};
use ts6_manager_shared::grok::{
    GrokCallbackResponse, GrokStatusResponse, GrokUnbindResponse, PairingSubmitRequest,
    PairingSubmitResponse, PairingView,
};

use crate::app_state::AppState;
use crate::auth::{jwt, password};
use crate::db::{connect_in_memory, migrations};
use crate::repos::users;

async fn fresh_state() -> AppState {
    let db = connect_in_memory().await.unwrap();
    migrations::run(&db).await.unwrap();
    crate::crypto::init("test-seed-grok");
    let control = crate::control::ControlBackendPool::new(false, db.clone());
    AppState {
        db: db.clone(),
        jwt_secret: Arc::new(b"test-secret-bytes-please-32-or-more".to_vec()),
        jwt_access_expiry: Duration::from_secs(900),
        jwt_refresh_expiry: Duration::from_secs(7 * 24 * 3600),
        setup_lock: Arc::new(Mutex::new(())),
        webquery: crate::webquery::WebQueryPool::new(false),
        control,
        ws_hub: crate::ws::Hub::new(),
        widget_cache: crate::widgets::WidgetCache::new(),
        music_bots: crate::music_bots::MusicBotService::default_for_tests(),
        sidecar: None,
        ssrf_resolver: Arc::new(ts6_ssrf::MockResolver::new()),
        moq_public_url: None,
        yt_cookie: std::sync::Arc::new(std::sync::RwLock::new(None)),
        yt_api_key: std::sync::Arc::new(std::sync::RwLock::new(None)),
        data_dir: std::path::PathBuf::from("./data"),
        music_dir: std::path::PathBuf::from("/data/music"),
        proxy_trust: crate::web::proxy::ProxyTrust::direct(),
        bug_reports: crate::bug_reports::unconfigured_sink(),
        grok: crate::grok::GrokRuntime::for_tests(db),
    }
}

fn app(state: AppState) -> Router {
    Router::new().merge(super::router()).with_state(state)
}

async fn seed_token(state: &AppState) -> String {
    let pw = "Hunter2!ok".to_string();
    let hash = tokio::task::spawn_blocking(move || password::hash_new(&pw))
        .await
        .unwrap()
        .unwrap();
    let row = users::insert(
        &state.db,
        users::NewUser {
            username: "admin".into(),
            passwordHash: hash,
            displayName: "admin".into(),
            role: "admin".into(),
            enabled: true,
        },
    )
    .await
    .unwrap();
    jwt::mint_access(
        row.id,
        "admin",
        "admin",
        state.jwt_access_expiry,
        &state.jwt_secret,
    )
    .unwrap()
}

async fn json<T: serde::de::DeserializeOwned>(resp: axum::http::Response<Body>) -> T {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "expected JSON, got {:?}: {e}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

#[tokio::test]
async fn get_pairing_returns_display_info_without_consuming() {
    let state = fresh_state().await;
    let start = start_pairing(
        state.grok.store.as_ref(),
        &state.grok.public_base_url,
        "srv-uid",
        "user-uid",
        Some("Test Server".into()),
        Some("Ada".into()),
        Some(12),
    )
    .await
    .unwrap();
    assert_eq!(
        start.pairing_url,
        format!("https://panel.example/pair/{}", start.nonce)
    );

    let app = app(state.clone());
    let req = Request::builder()
        .uri(format!("/api/grok/pair/{}", start.nonce))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let view: PairingView = json(resp).await;
    assert_eq!(view.ts_server_uid, "srv-uid");
    assert_eq!(view.ts_user_uid, "user-uid");
    assert_eq!(view.user_display_name.as_deref(), Some("Ada"));

    let req = Request::builder()
        .uri(format!("/api/grok/pair/{}", start.nonce))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn post_pairing_saves_encrypted_binding_and_consumes_nonce() {
    let state = fresh_state().await;
    let start = start_pairing(
        state.grok.store.as_ref(),
        &state.grok.public_base_url,
        "srv-uid",
        "user-uid",
        None,
        None,
        Some(3),
    )
    .await
    .unwrap();

    let body = PairingSubmitRequest {
        webhook_url: "https://hooks.example/grok".into(),
        webhook_secret: "hmac-material".into(),
        alias: Some("chief".into()),
    };
    let app = app(state.clone());
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/grok/pair/{}", start.nonce))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let done: PairingSubmitResponse = json(resp).await;
    assert_eq!(done.status, "linked");
    assert_eq!(done.alias.as_deref(), Some("chief"));

    let saved = state
        .grok
        .store
        .get_user_binding("srv-uid", "user-uid")
        .await
        .unwrap()
        .unwrap();
    assert!(saved.webhook_secret_enc.starts_with("grokenc:"));
    assert_ne!(saved.webhook_secret_enc, "hmac-material");

    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/grok/pair/{}", start.nonce))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn status_requires_auth_and_never_returns_secrets() {
    let state = fresh_state().await;
    state
        .grok
        .store
        .put_user_binding(StoredUserBinding {
            ts_server_uid: "srv".into(),
            ts_user_uid: "user".into(),
            webhook_url: "https://hooks.example/grok".into(),
            webhook_secret_enc: state.grok.cipher.seal("hmac-material").unwrap(),
            bot_aliases: vec!["chief".into()],
            shared_allowlist: vec![],
            voice_wake_enabled: true,
            vision_opt_in_allowed: false,
            last_verified_at: None,
        })
        .await
        .unwrap();

    let app = app(state.clone());
    let req = Request::builder()
        .uri("/api/grok/status")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let token = seed_token(&state).await;
    let req = Request::builder()
        .uri("/api/grok/status")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let raw = String::from_utf8_lossy(&bytes);
    assert!(!raw.contains("hmac-material"));
    assert!(!raw.contains("webhookSecret"));
    assert!(!raw.contains("grokenc:"));
    let status: GrokStatusResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status.transport.voice_chat, "unwired");
    assert_eq!(status.bindings.len(), 1);
    assert_eq!(status.bindings[0].aliases, vec!["chief".to_string()]);
    assert!(status.bindings[0].voice_wake_enabled);
}

#[tokio::test]
async fn unbind_deletes_the_user_binding() {
    let state = fresh_state().await;
    state
        .grok
        .store
        .put_user_binding(StoredUserBinding {
            ts_server_uid: "srv".into(),
            ts_user_uid: "user=".into(),
            webhook_url: "https://hooks.example/grok".into(),
            webhook_secret_enc: "grokenc:aa:bb".into(),
            bot_aliases: vec![],
            shared_allowlist: vec![],
            voice_wake_enabled: false,
            vision_opt_in_allowed: false,
            last_verified_at: None,
        })
        .await
        .unwrap();
    let token = seed_token(&state).await;
    let app = app(state.clone());
    let req = Request::builder()
        .method("DELETE")
        .uri("/api/grok/bindings?tsServerUid=srv&tsUserUid=user%3D")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: GrokUnbindResponse = json(resp).await;
    assert!(body.unbound);
    assert!(
        state
            .grok
            .store
            .get_user_binding("srv", "user=")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn callback_correlates_request_id_after_hmac() {
    let state = fresh_state().await;
    let secret_enc = state.grok.cipher.seal("hmac-material").unwrap();
    state
        .grok
        .store
        .put_user_binding(StoredUserBinding {
            ts_server_uid: "srv".into(),
            ts_user_uid: "user".into(),
            webhook_url: "https://hooks.example/grok".into(),
            webhook_secret_enc: secret_enc,
            bot_aliases: vec![],
            shared_allowlist: vec![],
            voice_wake_enabled: false,
            vision_opt_in_allowed: false,
            last_verified_at: None,
        })
        .await
        .unwrap();

    let payload = OutboundPayload {
        request_id: "req-cb".into(),
        ts_server_uid: "srv".into(),
        ts_user_uid: "user".into(),
        channel_id: None,
        modality: "dm".into(),
        text: "hello".into(),
        reply_callback_url: Some(state.grok.callback_url()),
    };
    state
        .grok
        .webhook
        .dispatch(
            "https://hooks.example/grok",
            "hmac-material",
            &payload,
            PendingRequest {
                request_id: "req-cb".into(),
                ts_server_uid: "srv".into(),
                ts_user_uid: "user".into(),
                owner_ts_user_uid: "user".into(),
                reply_target: ReplyTarget::Dm { client_id: 5 },
            },
        )
        .await
        .unwrap();

    let core_body = serde_json::to_vec(&ts6_grok_core::CallbackPayload {
        request_id: "req-cb".into(),
        text: "pong".into(),
    })
    .unwrap();
    let ts = "1700000099";
    let sig = ts6_grok_core::sign_body("hmac-material", ts, &core_body);

    let app = app(state.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/api/grok/callback")
        .header("content-type", "application/json")
        .header(TIMESTAMP_HEADER, ts)
        .header(SIGNATURE_HEADER, format!("sha256={sig}"))
        .body(Body::from(core_body))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let done: GrokCallbackResponse = json(resp).await;
    assert!(done.routed);
    assert_eq!(done.request_id, "req-cb");
}
