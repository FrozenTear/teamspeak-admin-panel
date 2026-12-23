//! HTTP surface for pairing, operator status, unbind, and Grok callbacks.
//!
//! Public (nonce is the credential):
//! - `GET  /api/grok/pair/{nonce}`
//! - `POST /api/grok/pair/{nonce}`
//!
//! Authenticated operator:
//! - `GET    /api/grok/status`
//! - `DELETE /api/grok/bindings`
//!
//! Grok Bot callback (HMAC, not panel JWT):
//! - `POST /api/grok/callback`

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ts6_grok_core::{
    CallbackPayload, PairingError, SIGNATURE_HEADER, TIMESTAMP_HEADER, WebhookError,
    complete_pairing, handle_callback, peek_pairing,
};
use ts6_manager_shared::grok::{
    GrokBindingStatus, GrokCallbackResponse, GrokErrorResponse, GrokServerBindingStatus,
    GrokStatusResponse, GrokTransportHealth, GrokUnbindQuery, GrokUnbindResponse,
    PairingSubmitRequest, PairingSubmitResponse, PairingView,
};

use crate::app_state::AppState;
use crate::auth::extractors::RequireAuth;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/grok/pair/{nonce}",
            get(get_pairing).post(post_pairing),
        )
        .route("/api/grok/status", get(get_status))
        .route("/api/grok/bindings", delete(delete_binding))
        .route("/api/grok/callback", post(post_callback))
}

fn err(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(GrokErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

async fn get_pairing(State(state): State<AppState>, Path(nonce): Path<String>) -> Response {
    match peek_pairing(state.grok.store.as_ref(), &nonce).await {
        Ok(peek) => Json(PairingView {
            nonce,
            ts_server_uid: peek.ts_server_uid,
            ts_user_uid: peek.ts_user_uid,
            server_display_name: peek.server_display_name,
            user_display_name: peek.user_display_name,
            expires_at: peek.expires_at,
        })
        .into_response(),
        Err(PairingError::InvalidNonce) => err(StatusCode::NOT_FOUND, "pairing nonce is invalid"),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "pairing lookup failed"),
    }
}

async fn post_pairing(
    State(state): State<AppState>,
    Path(nonce): Path<String>,
    Json(body): Json<PairingSubmitRequest>,
) -> Response {
    if body.webhook_url.trim().is_empty() || body.webhook_secret.trim().is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "webhook_url and webhook_secret are required",
        );
    }
    match complete_pairing(
        state.grok.store.as_ref(),
        state.grok.cipher.as_ref(),
        state.grok.webhook.as_ref(),
        &nonce,
        body.webhook_url.trim(),
        body.webhook_secret.trim(),
        body.alias.clone(),
    )
    .await
    {
        Ok(done) => Json(PairingSubmitResponse {
            status: "linked".into(),
            ts_server_uid: done.ts_server_uid,
            ts_user_uid: done.ts_user_uid,
            alias: done.alias,
        })
        .into_response(),
        Err(PairingError::InvalidNonce) => err(StatusCode::NOT_FOUND, "pairing nonce is invalid"),
        Err(PairingError::PingFailed) => {
            err(StatusCode::BAD_GATEWAY, "webhook verification ping failed")
        }
        Err(PairingError::UrlRejected) => err(StatusCode::BAD_REQUEST, "webhook URL rejected"),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "pairing failed"),
    }
}

async fn get_status(RequireAuth(_user): RequireAuth, State(state): State<AppState>) -> Response {
    let users = match state.grok.store.list_user_bindings().await {
        Ok(rows) => rows,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "status lookup failed"),
    };
    let servers = match state.grok.store.list_server_bindings().await {
        Ok(rows) => rows,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "status lookup failed"),
    };
    Json(GrokStatusResponse {
        transport: GrokTransportHealth {
            voice_chat: "unwired".into(),
            admin_control: "ready".into(),
        },
        bindings: users
            .into_iter()
            .map(|row| GrokBindingStatus {
                ts_server_uid: row.ts_server_uid,
                ts_user_uid: row.ts_user_uid,
                aliases: row.bot_aliases,
                last_verified_at: row.last_verified_at,
                voice_wake_enabled: row.voice_wake_enabled,
                vision_opt_in_allowed: row.vision_opt_in_allowed,
            })
            .collect(),
        server_bindings: servers
            .into_iter()
            .map(|row| GrokServerBindingStatus {
                ts_server_uid: row.ts_server_uid,
                last_verified_at: row.last_verified_at,
            })
            .collect(),
    })
    .into_response()
}

async fn delete_binding(
    RequireAuth(_user): RequireAuth,
    State(state): State<AppState>,
    Query(query): Query<GrokUnbindQuery>,
) -> Response {
    match state
        .grok
        .store
        .delete_user_binding(&query.ts_server_uid, &query.ts_user_uid)
        .await
    {
        Ok(unbound) => Json(GrokUnbindResponse {
            unbound,
            ts_server_uid: query.ts_server_uid,
            ts_user_uid: query.ts_user_uid,
        })
        .into_response(),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "unbind failed"),
    }
}

async fn post_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Grok Bot callbacks use the same snake_case field names as the
    // outbound webhook payload (`request_id`, `text`).
    let parsed: CallbackPayload = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return err(StatusCode::BAD_REQUEST, "invalid callback body"),
    };
    let Some(pending) = state.grok.webhook.peek_pending(&parsed.request_id).await else {
        return err(StatusCode::NOT_FOUND, "unknown request_id");
    };
    let binding = match state
        .grok
        .store
        .get_user_binding(&pending.ts_server_uid, &pending.owner_ts_user_uid)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return err(StatusCode::NOT_FOUND, "binding missing for callback"),
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "binding lookup failed"),
    };
    let secret = match state.grok.cipher.open(&binding.webhook_secret_enc) {
        Ok(s) => s,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "binding decrypt failed"),
    };
    let timestamp = headers
        .get(TIMESTAMP_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Voice transport is unwired in Phase 1. Correlation still consumes
    // the pending request after HMAC verification so a later Voice
    // implementation can attach reply routing without changing the HTTP
    // contract. When voice is absent, handle_callback skips send.
    let _ = state.grok.callback_url();
    match handle_callback(
        state.grok.webhook.as_ref(),
        &secret,
        timestamp,
        signature,
        &body,
        None,
    )
    .await
    {
        Ok(_) => Json(GrokCallbackResponse {
            routed: true,
            request_id: parsed.request_id,
        })
        .into_response(),
        Err(WebhookError::BadSignature) => {
            err(StatusCode::UNAUTHORIZED, "invalid callback signature")
        }
        Err(WebhookError::UnknownRequest) => err(StatusCode::NOT_FOUND, "unknown request_id"),
        Err(_) => err(StatusCode::BAD_GATEWAY, "callback routing failed"),
    }
}

#[cfg(test)]
mod tests;
