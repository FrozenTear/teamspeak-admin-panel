//! Spec §7.5 — `/api/servers` (list + create). PURA-22 slice 5.
//!
//! Phase 1 ships the two endpoints needed to unblock the FE selector:
//!
//! - `GET /api/servers` — `Y` (any authenticated user). Admins see every
//!   row; other roles see only the rows joined via `server_user_grant`.
//!   `apiKey` is omitted from every response by construction (spec §7.5);
//!   each row is augmented with `hasSshCredentials: !!sshUsername`.
//! - `POST /api/servers` — `Y+admin`. Body fields per spec §7.5;
//!   `apiKey` and `sshPassword` are AES-256-GCM-sealed before insert
//!   (spec §6.3).
//!
//! The per-server `PATCH/DELETE/test` and the dashboard count endpoint
//! land in their own follow-up tickets — see PURA-22 § "Out of scope".
//!
//! Security lenses applied:
//! - **AuthZ**: `RequireAdmin` extractor on `POST` so a moderator/viewer
//!   cannot smuggle a hostile server into the pool.
//! - **Cryptography**: seal happens before write; failure to seal aborts
//!   the request (no plaintext credential ever lands on disk).
//! - **Data protection**: response shape (`ServerSummary`) has no
//!   `apiKey` field — wire contract enforced by the type system.

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ts6_manager_shared::auth::ErrorResponse;
use ts6_manager_shared::servers::{CreateServerRequest, PatchServerRequest, ServerSummary};

use crate::app_state::AppState;
use crate::auth::extractors::{RequireAdmin, RequireAuth};
use crate::crypto;
use crate::repos::server_connections::{self, NewServerConnection, PatchServerConnection};
use crate::routes::{server_summary_from_row, server_summary_with_activity};

const DEFAULT_WEBQUERY_PORT: i64 = 10080;
const DEFAULT_SSH_PORT: i64 = 10022;

/// Build the `/api/servers` sub-router. Uses an absolute path so it can be
/// `merge`d at the top-level alongside the dashboard route — `nest` was
/// avoided because axum 0.8 enforces strict trailing-slash matching, and
/// spec §7.5 names the endpoint `/api/servers` (no trailing slash).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/servers", get(list).post(create))
        .route(
            "/api/servers/{id}",
            axum::routing::patch(patch_server).delete(delete_server),
        )
}

async fn list(
    State(state): State<AppState>,
    RequireAuth(user): RequireAuth,
) -> Result<Json<Vec<ServerSummary>>, Response> {
    // Admins see every row; everyone else is filtered by the
    // `server_user_grant` join (§6.6 + §7.5).
    let rows = if user.is_admin() {
        server_connections::list(&state.db).await.map_err(|e| {
            tracing::error!(err = %e, "list_servers: list query failed");
            internal()
        })?
    } else {
        server_connections::list_for_user(&state.db, user.id)
            .await
            .map_err(|e| {
                tracing::error!(err = %e, user_id = user.id, "list_servers: grant-join failed");
                internal()
            })?
    };
    Ok(Json(
        rows.into_iter()
            .map(|row| server_summary_with_activity(&state, row))
            .collect(),
    ))
}

async fn create(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Json(req): Json<CreateServerRequest>,
) -> Result<(StatusCode, Json<ServerSummary>), Response> {
    // Seal at rest BEFORE insert — if seal fails we never touch the DB,
    // and we never store plaintext alongside ciphertext (spec §6.3.2).
    let sealed_api_key = crypto::seal(&req.api_key).map_err(|e| {
        tracing::error!(err = %e, "create_server: apiKey seal failed");
        internal()
    })?;
    let sealed_ssh_password = match req.ssh_password.as_deref() {
        Some(s) if !s.is_empty() => Some(crypto::seal(s).map_err(|e| {
            tracing::error!(err = %e, "create_server: sshPassword seal failed");
            internal()
        })?),
        _ => None,
    };

    let new = NewServerConnection {
        name: req.name,
        host: req.host,
        webqueryPort: req.webquery_port.unwrap_or(DEFAULT_WEBQUERY_PORT),
        apiKey: sealed_api_key,
        useHttps: req.use_https.unwrap_or(false),
        sshPort: req.ssh_port.unwrap_or(DEFAULT_SSH_PORT),
        sshUsername: req.ssh_username.filter(|s| !s.is_empty()),
        sshPassword: sealed_ssh_password,
        queryBotChannel: None,
        queryBotNickname: None,
        sshBotNickname: None,
        enabled: true,
        controlPath: req.control_path.filter(|s| !s.is_empty()),
        sshAuthMethod: req.ssh_auth_method.filter(|s| !s.is_empty()),
        sshPrivateKey: None,
        sshKeyAgentSocket: None,
        sshHostKeyFingerprint: req.ssh_host_key_fingerprint.filter(|s| !s.is_empty()),
    };

    let row = server_connections::insert(&state.db, new)
        .await
        .map_err(|e| {
            tracing::error!(err = %e, "create_server: insert failed");
            internal()
        })?;
    Ok((StatusCode::CREATED, Json(server_summary_from_row(row))))
}

async fn patch_server(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(id): Path<i64>,
    Json(req): Json<PatchServerRequest>,
) -> Result<Json<ServerSummary>, Response> {
    // Validate controlPath if supplied.
    if let Some(ref cp) = req.control_path
        && !["webquery", "ssh"].contains(&cp.as_str())
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "controlPath must be 'webquery' or 'ssh'",
        ));
    }
    if let Some(ref am) = req.ssh_auth_method
        && !["password", "key", "agent"].contains(&am.as_str())
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "sshAuthMethod must be 'password', 'key', or 'agent'",
        ));
    }
    // An empty fingerprint used to clear the pin and re-arm TOFU. Omitting
    // the field still preserves the stored value. Clearing is not this field.
    if req
        .ssh_host_key_fingerprint
        .as_deref()
        .is_some_and(|s| s.trim().is_empty())
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "sshHostKeyFingerprint cannot be empty; omit the field to keep the current pin",
        ));
    }

    let sealed_api_key = match req.api_key.as_deref() {
        Some(s) if !s.is_empty() => Some(crypto::seal(s).map_err(|e| {
            tracing::error!(err = %e, "patch_server: apiKey seal failed");
            internal()
        })?),
        _ => None,
    };
    let sealed_ssh_password = match req.ssh_password.as_deref() {
        Some(s) if !s.is_empty() => Some(Some(crypto::seal(s).map_err(|e| {
            tracing::error!(err = %e, "patch_server: sshPassword seal failed");
            internal()
        })?)),
        Some(_) => Some(None), // explicit empty string → clear the field
        None => None,          // omitted → preserve existing
    };

    // Convert `Option<String>` wire fields to the double-option `Nullable<String>`
    // the repo expects: None = preserve, Some(None) = clear, Some(Some(s)) = set.
    fn nullable(v: Option<String>) -> Option<Option<String>> {
        v.map(|s| if s.is_empty() { None } else { Some(s) })
    }

    let patch = PatchServerConnection {
        name: req.name,
        host: req.host,
        webquery_port: req.webquery_port,
        api_key: sealed_api_key,
        use_https: req.use_https,
        ssh_port: req.ssh_port,
        ssh_username: nullable(req.ssh_username),
        ssh_password: sealed_ssh_password,
        control_path: req.control_path.filter(|s| !s.is_empty()),
        ssh_auth_method: req.ssh_auth_method.filter(|s| !s.is_empty()),
        ssh_host_key_fingerprint: nullable(req.ssh_host_key_fingerprint),
    };

    let row = server_connections::patch(&state.db, id, patch)
        .await
        .map_err(|e| {
            tracing::error!(err = %e, id, "patch_server: update failed");
            internal()
        })?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "server not found"))?;

    // Drop pooled clients so a rotated API key, SSH password, or a
    // corrected host-key fingerprint takes effect before process restart.
    state.webquery.remove(id).await;
    state.control.remove(id).await;

    Ok(Json(server_summary_with_activity(&state, row)))
}

/// PURA-222 — `DELETE /api/servers/{id}`. Admin-only. Returns `204 No
/// Content` on success, `404` when the row is missing. The
/// `server_connection_cascade` event in `0001_baseline.surql` (and the
/// `*_chapter4` / `*_video_source` follow-on events) wipe dependent rows;
/// this handler also evicts the cached pool clients so the dashboard route
/// surfaces "not found" immediately rather than continuing to dial the
/// just-deleted upstream from a stale [`crate::webquery::WebQueryClient`] /
/// [`crate::control::ControlBackend`].
async fn delete_server(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(id): Path<i64>,
) -> Result<StatusCode, Response> {
    // Confirm the row exists first so we can return 404 truthfully — a bare
    // DELETE on a missing record id silently no-ops on SurrealDB.
    let existing = server_connections::find_by_id(&state.db, id)
        .await
        .map_err(|e| {
            tracing::error!(err = %e, id, "delete_server: pre-check find_by_id failed");
            internal()
        })?;
    if existing.is_none() {
        return Err(err(StatusCode::NOT_FOUND, "server not found"));
    }

    server_connections::delete(&state.db, id)
        .await
        .map_err(|e| {
            tracing::error!(err = %e, id, "delete_server: repo delete failed");
            internal()
        })?;

    // Evict the cached upstream clients so the next dashboard fetch (or any
    // other per-server lookup) sees the row as gone instead of hitting a
    // stale keep-alive socket against the just-deleted server.
    state.webquery.remove(id).await;
    state.control.remove(id).await;

    Ok(StatusCode::NO_CONTENT)
}

fn err(status: StatusCode, body: &str) -> Response {
    (status, Json(ErrorResponse::new(body))).into_response()
}

fn internal() -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{jwt, password};
    use crate::db::{connect_in_memory, migrations};
    use crate::repos::{server_user_grants, users};
    use axum::body::Body;
    use axum::http::{HeaderValue, Method, Request};
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt;

    async fn fresh_state() -> AppState {
        let db = connect_in_memory().await.unwrap();
        migrations::run(&db).await.unwrap();
        crate::crypto::init("test-seed-pura-22");
        let control = crate::control::ControlBackendPool::new(false, db.clone());
        AppState {
            db,
            activity: Default::default(),
            jwt_secret: Arc::new(b"test-secret-bytes-please-32-or-more".to_vec()),
            jwt_access_expiry: Duration::from_secs(900),
            jwt_refresh_expiry: Duration::from_secs(7 * 24 * 3600),
            setup_lock: Arc::new(tokio::sync::Mutex::new(())),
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
        }
    }

    fn app(state: AppState) -> Router {
        Router::new().merge(router()).with_state(state)
    }

    fn json_body<T: serde::Serialize>(value: &T) -> Body {
        Body::from(serde_json::to_vec(value).unwrap())
    }

    async fn read_json<T: serde::de::DeserializeOwned>(resp: axum::http::Response<Body>) -> T {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "expected JSON, got {:?}: {e}",
                String::from_utf8_lossy(&bytes)
            )
        })
    }

    async fn seed_user(state: &AppState, username: &str, role: &str) -> i64 {
        let pw = "Hunter2!ok".to_string();
        let hash = tokio::task::spawn_blocking(move || password::hash_new(&pw))
            .await
            .unwrap()
            .unwrap();
        users::insert(
            &state.db,
            users::NewUser {
                username: username.into(),
                passwordHash: hash,
                displayName: username.into(),
                role: role.into(),
                enabled: true,
            },
        )
        .await
        .unwrap()
        .id
    }

    fn mint_token(state: &AppState, id: i64, username: &str, role: &str) -> String {
        jwt::mint_access(
            id,
            username,
            role,
            state.jwt_access_expiry,
            &state.jwt_secret,
        )
        .unwrap()
    }

    fn auth_header(token: &str) -> HeaderValue {
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
    }

    fn create_body() -> CreateServerRequest {
        CreateServerRequest {
            name: "Primary".into(),
            host: "ts.example.com".into(),
            webquery_port: Some(10080),
            api_key: "WEBQUERY-KEY-PLAINTEXT".into(),
            use_https: Some(true),
            ssh_port: Some(10022),
            ssh_username: Some("serveradmin".into()),
            ssh_password: Some("ssh-secret-pw".into()),
            control_path: None,
            ssh_auth_method: None,
            ssh_host_key_fingerprint: None,
        }
    }

    #[tokio::test]
    async fn admin_can_create_server_and_response_omits_secrets() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let app = app(state.clone());

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .header("content-type", "application/json")
                    .body(json_body(&create_body()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // Pull the response BODY into raw text so we can pin the spec
        // §7.5 invariant ("apiKey MUST NOT appear in any response") at
        // the wire level, not just the typed level. The trailing checks
        // also pin the D-SSH-AUTH (PURA-77) deviation gate: the new
        // SSHBridge auth fields MUST stay off `/api/servers` until
        // SecurityEngineer signs off on the public surface.
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let raw = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!raw.contains("apiKey"), "apiKey leaked: {raw}");
        assert!(!raw.contains("sshPassword"), "sshPassword leaked: {raw}");
        for forbidden in [
            "controlPath",
            "sshAuthMethod",
            "sshPrivateKey",
            "sshKeyAgentSocket",
            "sshHostKeyFingerprint",
        ] {
            assert!(
                !raw.contains(forbidden),
                "D-SSH-AUTH field `{forbidden}` leaked to /api/servers: {raw}"
            );
        }
        let body: ServerSummary = serde_json::from_str(&raw).unwrap();
        assert_eq!(body.name, "Primary");
        assert!(body.has_ssh_credentials);

        // DB-side: apiKey + sshPassword are sealed.
        let rows = server_connections::list(&state.db).await.unwrap();
        assert!(rows[0].apiKey.starts_with("enc:"));
        assert_eq!(
            crate::crypto::unseal(&rows[0].apiKey).unwrap(),
            "WEBQUERY-KEY-PLAINTEXT"
        );
    }

    #[tokio::test]
    async fn non_admin_cannot_create_server() {
        let state = fresh_state().await;
        let mid = seed_user(&state, "modr", "moderator").await;
        let vid = seed_user(&state, "view", "viewer").await;
        let app = app(state.clone());

        for (id, name, role) in [(mid, "modr", "moderator"), (vid, "view", "viewer")] {
            let token = mint_token(&state, id, name, role);
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/servers")
                        .header("authorization", auth_header(&token))
                        .header("content-type", "application/json")
                        .body(json_body(&create_body()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "role={role} must not be allowed to POST /api/servers"
            );
        }

        // No row was written — RBAC kicked in before the seal+insert path.
        let rows = server_connections::list(&state.db).await.unwrap();
        assert!(
            rows.is_empty(),
            "moderator/viewer must not be able to create server rows"
        );
    }

    #[tokio::test]
    async fn list_requires_authentication() {
        let state = fresh_state().await;
        let app = app(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/servers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn list_for_admin_returns_every_row() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let app = app(state.clone());

        // Seed two server rows directly via the repo (no grants on either).
        for n in 1..=2 {
            server_connections::insert(
                &state.db,
                NewServerConnection {
                    name: format!("Server{n}"),
                    host: "ts.example.com".into(),
                    webqueryPort: 10080,
                    apiKey: crate::crypto::seal("k").unwrap(),
                    useHttps: false,
                    sshPort: 10022,
                    sshUsername: None,
                    sshPassword: None,
                    queryBotChannel: None,
                    queryBotNickname: None,
                    sshBotNickname: None,
                    enabled: true,
                    controlPath: None,
                    sshAuthMethod: None,
                    sshPrivateKey: None,
                    sshKeyAgentSocket: None,
                    sshHostKeyFingerprint: None,
                },
            )
            .await
            .unwrap();
        }

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Vec<ServerSummary> = read_json(resp).await;
        assert_eq!(body.len(), 2, "admin must see every server");
    }

    /// Per-grant visibility for non-admins. Spec §7.5 + §6.6: a viewer
    /// only sees the servers they have a `server_user_grant` for.
    #[tokio::test]
    async fn list_for_non_admin_filters_by_grant_join() {
        let state = fresh_state().await;
        let vid = seed_user(&state, "view", "viewer").await;
        let token = mint_token(&state, vid, "view", "viewer");
        let app = app(state.clone());

        // Three servers; the viewer is granted access to the second only.
        let mut server_ids = Vec::new();
        for n in 1..=3 {
            let row = server_connections::insert(
                &state.db,
                NewServerConnection {
                    name: format!("Server{n}"),
                    host: "ts.example.com".into(),
                    webqueryPort: 10080,
                    apiKey: crate::crypto::seal("k").unwrap(),
                    useHttps: false,
                    sshPort: 10022,
                    sshUsername: None,
                    sshPassword: None,
                    queryBotChannel: None,
                    queryBotNickname: None,
                    sshBotNickname: None,
                    enabled: true,
                    controlPath: None,
                    sshAuthMethod: None,
                    sshPrivateKey: None,
                    sshKeyAgentSocket: None,
                    sshHostKeyFingerprint: None,
                },
            )
            .await
            .unwrap();
            server_ids.push(row.id);
        }
        server_user_grants::insert(&state.db, vid, server_ids[1])
            .await
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Vec<ServerSummary> = read_json(resp).await;
        assert_eq!(body.len(), 1, "viewer must see only granted servers");
        assert_eq!(body[0].id, server_ids[1]);
        assert_eq!(body[0].name, "Server2");
    }

    /// Non-admins with NO grants must see an empty list — never the
    /// admin's view by default.
    #[tokio::test]
    async fn list_for_non_admin_with_no_grants_returns_empty() {
        let state = fresh_state().await;
        let vid = seed_user(&state, "view", "viewer").await;
        let token = mint_token(&state, vid, "view", "viewer");
        let app = app(state.clone());

        for n in 1..=2 {
            server_connections::insert(
                &state.db,
                NewServerConnection {
                    name: format!("Server{n}"),
                    host: "ts.example.com".into(),
                    webqueryPort: 10080,
                    apiKey: crate::crypto::seal("k").unwrap(),
                    useHttps: false,
                    sshPort: 10022,
                    sshUsername: None,
                    sshPassword: None,
                    queryBotChannel: None,
                    queryBotNickname: None,
                    sshBotNickname: None,
                    enabled: true,
                    controlPath: None,
                    sshAuthMethod: None,
                    sshPrivateKey: None,
                    sshKeyAgentSocket: None,
                    sshHostKeyFingerprint: None,
                },
            )
            .await
            .unwrap();
        }

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: Vec<ServerSummary> = read_json(resp).await;
        assert!(body.is_empty(), "viewer with no grants must see empty list");
    }

    /// PURA-221 — `POST /api/servers` with `controlPath = "ssh"` persists the
    /// control path and auth method on the row.
    #[tokio::test]
    async fn create_server_with_control_path_ssh_persists_row() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let app = app(state.clone());

        let body = CreateServerRequest {
            control_path: Some("ssh".into()),
            ssh_auth_method: Some("password".into()),
            ssh_host_key_fingerprint: Some("SHA256:abc".into()),
            ..create_body()
        };

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .header("content-type", "application/json")
                    .body(json_body(&body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        let rows = server_connections::list(&state.db).await.unwrap();
        assert_eq!(rows[0].controlPath, "ssh");
        assert_eq!(rows[0].sshAuthMethod, "password");
        assert_eq!(rows[0].sshHostKeyFingerprint.as_deref(), Some("SHA256:abc"));
    }

    /// PURA-221 — `PATCH /api/servers/:id` re-seals a new sshPassword and
    /// updates controlPath without touching the apiKey ciphertext.
    #[tokio::test]
    async fn patch_server_reseals_ssh_password_and_updates_control_path() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let app = app(state.clone());

        // Create the server first.
        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .header("content-type", "application/json")
                    .body(json_body(&create_body()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_resp.status(), StatusCode::CREATED);
        let created: ServerSummary = read_json(create_resp).await;
        let server_id = created.id;

        // Capture existing apiKey ciphertext for preservation check.
        let pre_rows = server_connections::list(&state.db).await.unwrap();
        let api_key_ct = pre_rows[0].apiKey.clone();

        // PATCH — enable SSH without touching apiKey.
        let patch_body = ts6_manager_shared::servers::PatchServerRequest {
            ssh_username: Some("serveradmin".into()),
            ssh_password: Some("new-ssh-pw".into()),
            control_path: Some("ssh".into()),
            ssh_auth_method: Some("password".into()),
            ssh_host_key_fingerprint: Some("SHA256:xyz".into()),
            ..Default::default()
        };
        let patch_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri(format!("/api/servers/{server_id}"))
                    .header("authorization", auth_header(&token))
                    .header("content-type", "application/json")
                    .body(json_body(&patch_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), StatusCode::OK);

        let rows = server_connections::list(&state.db).await.unwrap();
        let row = &rows[0];
        // apiKey ciphertext unchanged (we didn't supply a new one).
        assert_eq!(
            row.apiKey, api_key_ct,
            "apiKey ciphertext must be preserved on PATCH without apiKey"
        );
        // sshPassword re-sealed with the new plaintext.
        let new_pw = row.sshPassword.as_deref().expect("sshPassword set");
        assert!(new_pw.starts_with("enc:"), "new sshPassword must be sealed");
        assert_eq!(crate::crypto::unseal(new_pw).unwrap(), "new-ssh-pw");
        assert_eq!(row.controlPath, "ssh");
        assert_eq!(row.sshHostKeyFingerprint.as_deref(), Some("SHA256:xyz"));
    }

    // ── PURA-222 — DELETE /api/servers/:id + touch_last_seen ───────────

    /// Helper — insert one server row directly via the repo. Mirrors
    /// `create_body()` shape but skips the HTTP layer so the assertions
    /// stay focused on the DELETE handler.
    async fn seed_server(state: &AppState) -> i64 {
        let new = NewServerConnection {
            name: "Primary".into(),
            host: "ts.example.com".into(),
            webqueryPort: 10080,
            apiKey: crate::crypto::seal("k").unwrap(),
            useHttps: false,
            sshPort: 10022,
            sshUsername: None,
            sshPassword: None,
            queryBotChannel: None,
            queryBotNickname: None,
            sshBotNickname: None,
            enabled: true,
            controlPath: None,
            sshAuthMethod: None,
            sshPrivateKey: None,
            sshKeyAgentSocket: None,
            sshHostKeyFingerprint: None,
        };
        server_connections::insert(&state.db, new).await.unwrap().id
    }

    #[tokio::test]
    async fn admin_can_delete_server_and_row_disappears() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let server_id = seed_server(&state).await;
        let app = app(state.clone());

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/servers/{server_id}"))
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let rows = server_connections::list(&state.db).await.unwrap();
        assert!(rows.is_empty(), "row must be removed: {rows:?}");
    }

    #[tokio::test]
    async fn delete_server_returns_404_when_id_missing() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let app = app(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/servers/9999")
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "DELETE on a missing id must surface 404, not silent 204"
        );
    }

    #[tokio::test]
    async fn non_admin_cannot_delete_server() {
        let state = fresh_state().await;
        let mid = seed_user(&state, "modr", "moderator").await;
        let server_id = seed_server(&state).await;
        let token = mint_token(&state, mid, "modr", "moderator");
        let app = app(state.clone());

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/servers/{server_id}"))
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let rows = server_connections::list(&state.db).await.unwrap();
        assert_eq!(rows.len(), 1, "non-admin DELETE must not remove rows");
    }

    /// PURA-222 — `lastSeenAt` rides the `GET /api/servers` response. A
    /// recorded-but-unflushed sighting must already show (read-through of
    /// the in-memory coalescer), and must still show once it is flushed.
    #[tokio::test]
    async fn touch_last_seen_surfaces_on_server_list_payload() {
        let state = fresh_state().await;
        let aid = seed_user(&state, "admin", "admin").await;
        let token = mint_token(&state, aid, "admin", "admin");
        let server_id = seed_server(&state).await;

        let app = app(state.clone());
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/servers")
                    .header("authorization", auth_header(&token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: Vec<ServerSummary> = read_json(resp).await;
        assert!(
            body[0].last_seen_at.is_none(),
            "fresh row must have lastSeenAt: null until first dashboard fetch"
        );

        let seen = chrono::Utc::now();
        state.activity.record_server_seen_at(server_id, seen);

        let list = || async {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/api/servers")
                        .header("authorization", auth_header(&token))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            read_json::<Vec<ServerSummary>>(resp).await
        };

        let body = list().await;
        assert_eq!(
            body[0].last_seen_at,
            Some(seen),
            "an unflushed sighting must surface through the in-memory value: {body:?}"
        );
        assert!(
            server_connections::find_by_id(&state.db, server_id)
                .await
                .unwrap()
                .unwrap()
                .lastSeenAt
                .is_none(),
            "recording must not write the row on the request path"
        );

        assert_eq!(state.activity.flush(&state.db).await, 1);
        let body = list().await;
        assert_eq!(
            body[0].last_seen_at,
            Some(seen),
            "post-flush row must surface the same lastSeenAt from the DB: {body:?}"
        );
        assert_eq!(state.activity.pending_len(), 0);
    }
}
