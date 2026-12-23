//! Integration tests for the `/api/moderation/*` surface — PURA-286.
//!
//! Coverage: the `RequirePermission` gate (viewer denied, moderator role
//! default allowed, explicit-grant path), the case state machine
//! (`open → actioned → resolved` + reopen, with the illegal transitions
//! rejected), the timeline-row + audit-row pairing, and the per-subject
//! history fan-in. Kick / ban / mute TS6 dispatch is verified against the
//! live fixture by `9.0-qa`; here the `note` action exercises the
//! append + state-machine path without a backend round-trip.

use super::router;
use crate::app_state::AppState;
use crate::auth::{jwt, password};
use crate::db::{connect_in_memory, migrations};
use crate::repos::{admin_audit_log, user_permissions, users};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use http_body_util::BodyExt;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use ts6_manager_shared::admin::Page;
use ts6_manager_shared::moderation as wire;

async fn fresh_state() -> AppState {
    let db = connect_in_memory().await.unwrap();
    migrations::run(&db).await.unwrap();
    crate::crypto::init("test-seed-pura-286");
    let control = crate::control::ControlBackendPool::new(false, db.clone());
    AppState {
        db: db.clone(),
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
        grok: crate::grok::GrokRuntime::for_tests(db.clone()),
    }
}

fn app(state: AppState) -> Router {
    Router::new().merge(router()).with_state(state)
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

/// First `server_connection` in a fresh DB is id `1`, which the fixtures
/// below (`open_case_req`, complaint queries, seeded reports) hard-code.
async fn seed_server(state: &AppState) -> i64 {
    let id = insert_server(state, "Primary").await;
    assert_eq!(id, 1, "moderation fixtures pin serverConfigId = 1");
    id
}

async fn insert_server(state: &AppState, name: &str) -> i64 {
    crate::repos::server_connections::insert(
        &state.db,
        crate::repos::server_connections::NewServerConnection {
            name: name.into(),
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
    .unwrap()
    .id
}

async fn grant(state: &AppState, user_id: i64, server_id: i64) {
    crate::repos::server_user_grants::insert(&state.db, user_id, server_id)
        .await
        .unwrap();
}

fn mint(state: &AppState, id: i64, username: &str, role: &str) -> String {
    jwt::mint_access(
        id,
        username,
        role,
        state.jwt_access_expiry,
        &state.jwt_secret,
    )
    .unwrap()
}

fn auth(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
}

fn json_body<T: serde::Serialize>(v: &T) -> Body {
    Body::from(serde_json::to_vec(v).unwrap())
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

fn get(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("authorization", auth(token))
        .body(Body::empty())
        .unwrap()
}

fn post<T: serde::Serialize>(uri: &str, token: &str, body: &T) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("authorization", auth(token))
        .header("content-type", "application/json")
        .body(json_body(body))
        .unwrap()
}

fn open_case_req() -> wire::OpenCaseRequest {
    wire::OpenCaseRequest {
        server_config_id: 1,
        virtual_server_id: 1,
        subject_uid: "uid-subject".into(),
        subject_nickname_snapshot: "Troublemaker".into(),
        reason: "spam".into(),
        origin: None,
        origin_ref: None,
    }
}

#[tokio::test]
async fn viewer_without_grants_is_forbidden_on_case_list() {
    let state = fresh_state().await;
    let vid = seed_user(&state, "view", "viewer").await;
    let token = mint(&state, vid, "view", "viewer");
    let resp = app(state)
        .oneshot(get("/api/moderation/cases", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unauthenticated_request_is_rejected() {
    let state = fresh_state().await;
    let resp = app(state)
        .oneshot(
            Request::builder()
                .uri("/api/moderation/cases")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn moderator_opens_lists_and_reads_a_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let mid = seed_user(&state, "mod", "moderator").await;
    grant(&state, mid, 1).await;
    let token = mint(&state, mid, "mod", "moderator");
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let case: wire::ModerationCase = read_json(resp).await;
    assert_eq!(case.status, "open");
    assert_eq!(case.origin, "operator");
    assert_eq!(case.subject_uid, "uid-subject");
    assert_eq!(case.opened_by_user_id, Some(mid));

    let resp = app
        .clone()
        .oneshot(get("/api/moderation/cases", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 1);
    assert_eq!(page.items.len(), 1);

    let resp = app
        .oneshot(get(&format!("/api/moderation/cases/{}", case.id), &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let detail: wire::CaseDetail = read_json(resp).await;
    assert_eq!(detail.case.id, case.id);
    assert!(detail.timeline.is_empty());
}

#[tokio::test]
async fn open_case_rejects_blank_reason() {
    let state = fresh_state().await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let mut req = open_case_req();
    req.reason = "   ".into();
    let resp = app(state)
        .oneshot(post("/api/moderation/cases", &token, &req))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn detail_404_for_missing_case() {
    let state = fresh_state().await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let resp = app(state)
        .oneshot(get("/api/moderation/cases/9999", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn note_action_appends_timeline_and_actions_the_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    // A `note` action does not touch TS6 and does not move the state.
    let note_action = wire::AppendActionRequest {
        action_kind: "note".into(),
        reason: "left a warning in chat".into(),
        clid: None,
        ip: None,
        ban_duration_secs: None,
    };
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions", case.id),
            &token,
            &note_action,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let action: wire::ModerationCaseAction = read_json(resp).await;
    assert_eq!(action.action_kind, "note");
    assert_eq!(action.case_id, case.id);

    let resp = app
        .oneshot(get(&format!("/api/moderation/cases/{}", case.id), &token))
        .await
        .unwrap();
    let detail: wire::CaseDetail = read_json(resp).await;
    assert_eq!(detail.timeline.len(), 1);
    // `note` is not punitive — the case stays `open`.
    assert_eq!(detail.case.status, "open");
}

#[tokio::test]
async fn action_requires_clid_for_kick() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    let kick = wire::AppendActionRequest {
        action_kind: "kick".into(),
        reason: "flooding".into(),
        clid: None,
        ip: None,
        ban_duration_secs: None,
    };
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions", case.id),
            &token,
            &kick,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn action_denied_without_the_catalog_permission() {
    let state = fresh_state().await;
    // `check_write` rejects viewers even when the catalog grants
    // `case.manage` and a `server_user_grant` exists. Viewers never
    // mutate. Catalog denial for a role that *can* pass `check_write`
    // is `ban_ip` (the one permission a moderator lacks by default).
    seed_server(&state).await;
    let vid = seed_user(&state, "view", "viewer").await;
    user_permissions::replace_all(
        &state.db,
        vid,
        vid,
        &[
            "moderation.case.view".to_string(),
            "moderation.case.manage".to_string(),
        ],
    )
    .await
    .unwrap();
    grant(&state, vid, 1).await;
    let token = mint(&state, vid, "view", "viewer");

    let resp = app(state)
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ban_ip_denied_for_moderator_without_explicit_grant() {
    let state = fresh_state().await;
    // A `moderator` holds the role default set — the whole catalog *except*
    // `moderation.action.ban_ip`. So a `ban_ip` action is forbidden until
    // the address gate is granted per-user (PURA-290).
    seed_server(&state).await;
    let mid = seed_user(&state, "mod", "moderator").await;
    grant(&state, mid, 1).await;
    let token = mint(&state, mid, "mod", "moderator");
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    let ban_ip = wire::AppendActionRequest {
        action_kind: "ban_ip".into(),
        reason: "open proxy".into(),
        clid: None,
        ip: Some("203.0.113.7".into()),
        ban_duration_secs: None,
    };
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions", case.id),
            &token,
            &ban_ip,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ban_ip_with_grant_passes_the_gate_and_requires_an_ip() {
    let state = fresh_state().await;
    // Granting `moderation.action.ban_ip` lets the request past the
    // permission gate — it then reaches `ip` validation. A 400 here (rather
    // than the 403 the un-granted moderator gets above) proves the catalog
    // permission now gates a real call path.
    seed_server(&state).await;
    let mid = seed_user(&state, "mod", "moderator").await;
    grant(&state, mid, 1).await;
    user_permissions::replace_all(
        &state.db,
        mid,
        mid,
        &[
            "moderation.case.view".to_string(),
            "moderation.case.manage".to_string(),
            "moderation.action.ban_ip".to_string(),
        ],
    )
    .await
    .unwrap();
    let token = mint(&state, mid, "mod", "moderator");
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    let ban_ip = wire::AppendActionRequest {
        action_kind: "ban_ip".into(),
        reason: "open proxy".into(),
        clid: None,
        ip: None,
        ban_duration_secs: None,
    };
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions", case.id),
            &token,
            &ban_ip,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn resolve_then_reopen_walks_the_state_machine() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state.clone());

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    // resolve
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", case.id),
            &token,
            &wire::ResolveCaseRequest {
                resolution_note: "warned, no recurrence".into(),
                false_positive: None,
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resolved: wire::ModerationCase = read_json(resp).await;
    assert_eq!(resolved.status, "resolved");
    assert!(resolved.resolved_at.is_some());

    // double-resolve is a conflict
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", case.id),
            &token,
            &wire::ResolveCaseRequest {
                resolution_note: "again".into(),
                false_positive: None,
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // reopen
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/reopen", case.id),
            &token,
            &wire::ReopenCaseRequest {
                reason: "subject re-offended".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let reopened: wire::ModerationCase = read_json(resp).await;
    assert_eq!(reopened.status, "open");
    assert!(reopened.resolved_at.is_none());

    // reopening an open case is a conflict
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/reopen", case.id),
            &token,
            &wire::ReopenCaseRequest {
                reason: "nope".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // resolve + reopen each appended a timeline row and an audit row.
    let (audit, total) =
        admin_audit_log::list(&state.db, &admin_audit_log::ListFilter::default(), 50, 0)
            .await
            .unwrap();
    assert!(total >= 3, "open + resolve + reopen audit rows");
    assert!(audit.iter().any(|r| r.kind == "moderationCaseResolved"));
    assert!(audit.iter().any(|r| r.kind == "moderationCaseReopened"));
}

#[tokio::test]
async fn resolve_requires_a_resolution_note() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", case.id),
            &token,
            &wire::ResolveCaseRequest {
                resolution_note: "  ".into(),
                false_positive: None,
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn notes_create_list_and_history_fan_in() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);
    let uid = "uid-subject";

    // open a case so history has both a case and a note to fan in.
    app.clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/subjects/{uid}/notes"),
            &token,
            &wire::CreateNoteRequest {
                body: "knows the rules, ignored a warning".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .clone()
        .oneshot(get(
            &format!("/api/moderation/subjects/{uid}/notes"),
            &token,
        ))
        .await
        .unwrap();
    let notes: Vec<wire::ModerationNote> = read_json(resp).await;
    assert_eq!(notes.len(), 1);

    let resp = app
        .oneshot(get(
            &format!("/api/moderation/subjects/{uid}/history"),
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let history: wire::SubjectHistory = read_json(resp).await;
    assert_eq!(history.subject_uid, uid);
    assert_eq!(history.cases.len(), 1);
    assert_eq!(history.notes.len(), 1);
}

#[tokio::test]
async fn note_create_rejects_blank_body() {
    let state = fresh_state().await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let resp = app(state)
        .oneshot(post(
            "/api/moderation/subjects/uid-x/notes",
            &token,
            &wire::CreateNoteRequest { body: "".into() },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// ---- TS6 complaint sub-surface (PURA-289) ----------------------------

const COMPLAINTS_URI: &str = "/api/moderation/complaints?serverConfigId=1&virtualServerId=1";

fn resolve_complaint_req() -> wire::ResolveComplaintRequest {
    wire::ResolveComplaintRequest {
        server_config_id: 1,
        virtual_server_id: 1,
        tcldbid: 5,
        fcldbid: Some(3),
    }
}

#[tokio::test]
async fn viewer_without_grants_is_forbidden_on_complaint_list() {
    let state = fresh_state().await;
    let vid = seed_user(&state, "view", "viewer").await;
    let token = mint(&state, vid, "view", "viewer");
    let resp = app(state)
        .oneshot(get(COMPLAINTS_URI, &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn viewer_without_grants_is_forbidden_on_complaint_resolve() {
    let state = fresh_state().await;
    let vid = seed_user(&state, "view", "viewer").await;
    let token = mint(&state, vid, "view", "viewer");
    let resp = app(state)
        .oneshot(post(
            "/api/moderation/complaints/resolve",
            &token,
            &resolve_complaint_req(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unauthenticated_complaint_list_is_rejected() {
    let state = fresh_state().await;
    let resp = app(state)
        .oneshot(
            Request::builder()
                .uri(COMPLAINTS_URI)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn complaint_list_404_when_server_connection_absent() {
    // A moderator passes the `ComplaintView` gate by role default, but
    // with no `server_connection` row the backend lookup is a 404.
    let state = fresh_state().await;
    let mid = seed_user(&state, "mod", "moderator").await;
    let token = mint(&state, mid, "mod", "moderator");
    let resp = app(state)
        .oneshot(get(COMPLAINTS_URI, &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn complaint_resolve_404_when_server_connection_absent() {
    let state = fresh_state().await;
    let mid = seed_user(&state, "mod", "moderator").await;
    let token = mint(&state, mid, "mod", "moderator");
    let resp = app(state)
        .oneshot(post(
            "/api/moderation/complaints/resolve",
            &token,
            &resolve_complaint_req(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── PURA-303 — automod review & override surface ────────────────────────

/// An `origin = automod` case with the `<ruleKey>:<flowId>` origin-ref
/// the 9.1.2 bridge writes.
fn automod_case_req(uid: &str, rule_key: &str, flow_id: i64) -> wire::OpenCaseRequest {
    wire::OpenCaseRequest {
        server_config_id: 1,
        virtual_server_id: 1,
        subject_uid: uid.into(),
        subject_nickname_snapshot: uid.into(),
        reason: "automod: flood".into(),
        origin: Some("automod".into()),
        origin_ref: Some(format!("{rule_key}:{flow_id}")),
    }
}

async fn open_case(app: &Router, token: &str, req: &wire::OpenCaseRequest) -> wire::ModerationCase {
    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", token, req))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    read_json(resp).await
}

#[tokio::test]
async fn case_list_origin_filter_isolates_automod() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    open_case(&app, &token, &open_case_req()).await;
    open_case(&app, &token, &automod_case_req("uid-bot", "bad-name", 7)).await;

    let resp = app
        .clone()
        .oneshot(get("/api/moderation/cases?origin=automod", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].origin, "automod");

    let resp = app
        .clone()
        .oneshot(get("/api/moderation/cases?origin=operator", &token))
        .await
        .unwrap();
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].origin, "operator");

    // An out-of-vocabulary origin is a 400, not an empty page.
    let resp = app
        .oneshot(get("/api/moderation/cases?origin=bogus", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn automod_false_positive_resolve_tags_the_resolve_action() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let case = open_case(&app, &token, &automod_case_req("uid-fp", "bad-name", 7)).await;

    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", case.id),
            &token,
            &wire::ResolveCaseRequest {
                resolution_note: "rule misfired on a legitimate nickname".into(),
                false_positive: Some(true),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .oneshot(get(&format!("/api/moderation/cases/{}", case.id), &token))
        .await
        .unwrap();
    let detail: wire::CaseDetail = read_json(resp).await;
    let resolve_row = detail
        .timeline
        .iter()
        .find(|a| a.action_kind == "resolve")
        .expect("resolve timeline row");
    assert_eq!(
        resolve_row
            .payload
            .as_ref()
            .and_then(|p| p.get("falsePositive"))
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
}

#[tokio::test]
async fn false_positive_flag_is_ignored_on_an_operator_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let case = open_case(&app, &token, &open_case_req()).await;
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", case.id),
            &token,
            &wire::ResolveCaseRequest {
                resolution_note: "warned".into(),
                false_positive: Some(true),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .oneshot(get(&format!("/api/moderation/cases/{}", case.id), &token))
        .await
        .unwrap();
    let detail: wire::CaseDetail = read_json(resp).await;
    let resolve_row = detail
        .timeline
        .iter()
        .find(|a| a.action_kind == "resolve")
        .expect("resolve timeline row");
    // The flag is meaningful only for automod cases — an operator case
    // gets a plain `resolve` row with no `falsePositive` tag.
    assert!(
        resolve_row
            .payload
            .as_ref()
            .and_then(|p| p.get("falsePositive"))
            .is_none()
    );
}

#[tokio::test]
async fn automod_metrics_reports_per_rule_rows() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    // Two cases for `bad-name`, one for `flood`.
    let fp_case = open_case(&app, &token, &automod_case_req("uid-1", "bad-name", 7)).await;
    open_case(&app, &token, &automod_case_req("uid-2", "bad-name", 7)).await;
    open_case(&app, &token, &automod_case_req("uid-3", "flood", 9)).await;

    // Resolve one `bad-name` case as a false positive.
    app.clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", fp_case.id),
            &token,
            &wire::ResolveCaseRequest {
                resolution_note: "misfire".into(),
                false_positive: Some(true),
            },
        ))
        .await
        .unwrap();

    let resp = app
        .oneshot(get(
            "/api/moderation/automod/metrics?serverConfigId=1&virtualServerId=1",
            &token,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let rows: Vec<wire::AutomodRuleMetrics> = read_json(resp).await;

    let bad_name = rows
        .iter()
        .find(|r| r.rule_key == "bad-name")
        .expect("bad-name row");
    assert_eq!(bad_name.cases_total, 2);
    assert_eq!(bad_name.false_positives, 1);

    let flood = rows
        .iter()
        .find(|r| r.rule_key == "flood")
        .expect("flood row");
    assert_eq!(flood.cases_total, 1);
    assert_eq!(flood.false_positives, 0);
    // Busiest rule first.
    assert_eq!(rows[0].rule_key, "bad-name");
}

#[tokio::test]
async fn revert_is_rejected_on_a_non_automod_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let case = open_case(&app, &token, &open_case_req()).await;
    // The origin check fires before the action is even loaded.
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions/1/revert", case.id),
            &token,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn revert_404_for_a_missing_action() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let case = open_case(&app, &token, &automod_case_req("uid-x", "bad-name", 7)).await;
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions/9999/revert", case.id),
            &token,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn revert_rejects_an_unrevertable_action_kind() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    let case = open_case(&app, &token, &automod_case_req("uid-n", "bad-name", 7)).await;
    // A `note` action touches no backend — append one, then try to revert
    // it. Only `mute` / `ban` are revertable.
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions", case.id),
            &token,
            &wire::AppendActionRequest {
                action_kind: "note".into(),
                reason: "context".into(),
                clid: None,
                ip: None,
                ban_duration_secs: None,
            },
        ))
        .await
        .unwrap();
    let note: wire::ModerationCaseAction = read_json(resp).await;

    let resp = app
        .oneshot(post(
            &format!(
                "/api/moderation/cases/{}/actions/{}/revert",
                case.id, note.id
            ),
            &token,
            &serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// ── Phase 9.2 — report triage + appeal decisions (PURA-308) ─────────────

/// Seed a `pending` report directly through the repo — the public
/// submit handler is the 9.2-public-routes workstream, out of scope here.
async fn seed_report(state: &AppState, subject: &str) -> i64 {
    crate::repos::moderation_reports::insert(
        &state.db,
        crate::repos::moderation_reports::NewModerationReport {
            serverConfigId: 1,
            virtualServerId: 1,
            reporterUid: "reporter-uid".into(),
            subjectUidOrNickname: subject.into(),
            category: "harassment".into(),
            statement: "was abusive in voice chat".into(),
            evidenceUrl: None,
            sourceIpHash: "hash-report".into(),
        },
    )
    .await
    .unwrap()
    .id
}

/// Seed an `appealed` case with one `pending` appeal — mirrors the state
/// the 9.2-public-routes appeal-submit handler leaves behind.
async fn seed_appealed_case(state: &AppState, subject: &str) -> (i64, i64) {
    let case = crate::repos::moderation_cases::insert(
        &state.db,
        crate::repos::moderation_cases::NewModerationCase {
            serverConfigId: 1,
            virtualServerId: 1,
            subjectUid: subject.into(),
            subjectNicknameSnapshot: "Subj".into(),
            origin: "operator".into(),
            originRef: None,
            reason: "banned for spam".into(),
            openedByUserId: Some(1),
        },
    )
    .await
    .unwrap();
    crate::repos::moderation_cases::set_status(&state.db, case.id, "appealed", None)
        .await
        .unwrap();
    let appeal = crate::repos::moderation_appeals::insert(
        &state.db,
        crate::repos::moderation_appeals::NewModerationAppeal {
            caseId: case.id,
            submitterUid: subject.into(),
            identityProof: "appeal_token tk-1".into(),
            statement: "I was not the one spamming".into(),
            sourceIpHash: "hash-appeal".into(),
        },
    )
    .await
    .unwrap();
    (case.id, appeal.id)
}

#[tokio::test]
async fn viewer_is_forbidden_on_report_list() {
    let state = fresh_state().await;
    let vid = seed_user(&state, "view", "viewer").await;
    let token = mint(&state, vid, "view", "viewer");
    let resp = app(state)
        .oneshot(get("/api/moderation/reports", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn report_list_returns_pending_then_promote_opens_a_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let report_id = seed_report(&state, "uid-bad").await;
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(get("/api/moderation/reports", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let reports: Vec<wire::ModerationReport> = read_json(resp).await;
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, "pending");

    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/reports/{report_id}/promote"),
            &token,
            &wire::PromoteReportRequest {
                reason: "verified harassment".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let case: wire::ModerationCase = read_json(resp).await;
    assert_eq!(case.origin, "report");
    assert_eq!(case.origin_ref, Some(report_id.to_string()));
    assert_eq!(case.reason, "verified harassment");
    assert_eq!(case.subject_uid, "uid-bad");

    // The promoted report leaves the pending queue.
    let resp = app
        .oneshot(get("/api/moderation/reports", &token))
        .await
        .unwrap();
    let reports: Vec<wire::ModerationReport> = read_json(resp).await;
    assert!(reports.is_empty(), "promoted report is no longer pending");
}

#[tokio::test]
async fn report_dismiss_closes_without_opening_a_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let report_id = seed_report(&state, "uid-noise").await;
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/reports/{report_id}/dismiss"),
            &token,
            &wire::DismissReportRequest::default(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let report: wire::ModerationReport = read_json(resp).await;
    assert_eq!(report.status, "dismissed");
    assert!(report.case_id.is_none());

    // No case was opened.
    let resp = app
        .oneshot(get("/api/moderation/cases", &token))
        .await
        .unwrap();
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 0);
}

#[tokio::test]
async fn report_promote_twice_is_a_conflict() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let report_id = seed_report(&state, "uid-dup").await;
    let app = app(state);

    let promote = || {
        post(
            &format!("/api/moderation/reports/{report_id}/promote"),
            &token,
            &wire::PromoteReportRequest {
                reason: "first triage".into(),
            },
        )
    };
    let resp = app.clone().oneshot(promote()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let resp = app.oneshot(promote()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn report_promote_rejects_blank_reason() {
    let state = fresh_state().await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let report_id = seed_report(&state, "uid-x").await;
    let resp = app(state)
        .oneshot(post(
            &format!("/api/moderation/reports/{report_id}/promote"),
            &token,
            &wire::PromoteReportRequest {
                reason: "   ".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn appealed_status_filter_surfaces_the_case() {
    let state = fresh_state().await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let (case_id, _) = seed_appealed_case(&state, "uid-appellant").await;

    let resp = app(state)
        .oneshot(get("/api/moderation/cases?status=appealed", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, case_id);
    assert_eq!(page.items[0].status, "appealed");
}

#[tokio::test]
async fn appeal_uphold_resolves_the_case() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let (case_id, _) = seed_appealed_case(&state, "uid-up").await;
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{case_id}/appeal/uphold"),
            &token,
            &wire::DecideAppealRequest::default(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let case: wire::ModerationCase = read_json(resp).await;
    assert_eq!(case.status, "resolved");

    let resp = app
        .oneshot(get(&format!("/api/moderation/cases/{case_id}"), &token))
        .await
        .unwrap();
    let detail: wire::CaseDetail = read_json(resp).await;
    assert_eq!(detail.appeals.len(), 1);
    assert_eq!(detail.appeals[0].status, "upheld");
    assert!(
        detail
            .timeline
            .iter()
            .any(|a| a.action_kind == "appeal_decided"),
        "uphold appends an appeal_decided timeline row"
    );
}

#[tokio::test]
async fn appeal_overturn_resolves_the_case() {
    // A case with no ban on its timeline — the overturn records the
    // decision with no TS6 reversal dispatch (`reversal: none`).
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let (case_id, _) = seed_appealed_case(&state, "uid-over").await;
    let app = app(state);

    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{case_id}/appeal/overturn"),
            &token,
            &wire::DecideAppealRequest {
                decision_note: Some("evidence did not hold up".into()),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let case: wire::ModerationCase = read_json(resp).await;
    assert_eq!(case.status, "resolved");

    let resp = app
        .oneshot(get(&format!("/api/moderation/cases/{case_id}"), &token))
        .await
        .unwrap();
    let detail: wire::CaseDetail = read_json(resp).await;
    assert_eq!(detail.appeals[0].status, "overturned");
    assert_eq!(
        detail.appeals[0].decision_note.as_deref(),
        Some("evidence did not hold up")
    );
}

#[tokio::test]
async fn appeal_decision_requires_appealed_status() {
    let state = fresh_state().await;
    seed_server(&state).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let token = mint(&state, aid, "admin", "admin");
    let app = app(state);

    // A freshly-opened case is `open`, not `appealed`.
    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &token, &open_case_req()))
        .await
        .unwrap();
    let case: wire::ModerationCase = read_json(resp).await;

    let resp = app
        .oneshot(post(
            &format!("/api/moderation/cases/{}/appeal/uphold", case.id),
            &token,
            &wire::DecideAppealRequest::default(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

/// Moderator granted only on server A cannot read or mutate server B.
/// Admin stays unfiltered. Notes stay UID-scoped (no `serverConfigId`).
#[tokio::test]
async fn moderator_grant_on_a_cannot_touch_server_b() {
    let state = fresh_state().await;
    let server_a = insert_server(&state, "A").await;
    let server_b = insert_server(&state, "B").await;
    let mid = seed_user(&state, "mod", "moderator").await;
    grant(&state, mid, server_a).await;
    let aid = seed_user(&state, "admin", "admin").await;
    let mod_token = mint(&state, mid, "mod", "moderator");
    let admin_token = mint(&state, aid, "admin", "admin");
    let app = app(state.clone());

    let mut on_a = open_case_req();
    on_a.server_config_id = server_a;
    on_a.subject_uid = "uid-shared".into();
    let case_a = open_case(&app, &mod_token, &on_a).await;

    let mut on_b = open_case_req();
    on_b.server_config_id = server_b;
    on_b.subject_uid = "uid-shared".into();
    let case_b = open_case(&app, &admin_token, &on_b).await;

    // Opening against B is refused; A stays writable.
    let resp = app
        .clone()
        .oneshot(post("/api/moderation/cases", &mod_token, &on_b))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let note = wire::AppendActionRequest {
        action_kind: "note".into(),
        reason: "seen it".into(),
        clid: None,
        ip: None,
        ban_duration_secs: None,
    };
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/actions", case_b.id),
            &mod_token,
            &note,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = app
        .clone()
        .oneshot(post(
            &format!("/api/moderation/cases/{}/resolve", case_b.id),
            &mod_token,
            &wire::ResolveCaseRequest {
                resolution_note: "nope".into(),
                false_positive: None,
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // B's case is unchanged.
    let resp = app
        .clone()
        .oneshot(get(
            &format!("/api/moderation/cases/{}", case_b.id),
            &admin_token,
        ))
        .await
        .unwrap();
    let detail: wire::CaseDetail = read_json(resp).await;
    assert_eq!(detail.case.status, "open");
    assert!(detail.timeline.is_empty());

    // List hides B. Detail of B is forbidden. A is visible.
    let resp = app
        .clone()
        .oneshot(get("/api/moderation/cases", &mod_token))
        .await
        .unwrap();
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].id, case_a.id);
    assert_eq!(page.items[0].server_config_id, server_a);

    let resp = app
        .clone()
        .oneshot(get(
            &format!("/api/moderation/cases/{}", case_b.id),
            &mod_token,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = app
        .clone()
        .oneshot(get("/api/moderation/cases", &admin_token))
        .await
        .unwrap();
    let page: Page<wire::ModerationCase> = read_json(resp).await;
    assert_eq!(page.total, 2);

    // History fans in only the granted server's case.
    let resp = app
        .clone()
        .oneshot(get(
            "/api/moderation/subjects/uid-shared/history",
            &mod_token,
        ))
        .await
        .unwrap();
    let history: wire::SubjectHistory = read_json(resp).await;
    assert_eq!(history.cases.len(), 1);
    assert_eq!(history.cases[0].id, case_a.id);
    assert!(history.actions.is_empty());

    // Reports on B are hidden and cannot be triaged.
    let report_b = crate::repos::moderation_reports::insert(
        &state.db,
        crate::repos::moderation_reports::NewModerationReport {
            serverConfigId: server_b,
            virtualServerId: 1,
            reporterUid: "reporter-uid".into(),
            subjectUidOrNickname: "uid-b".into(),
            category: "harassment".into(),
            statement: "was abusive".into(),
            evidenceUrl: None,
            sourceIpHash: "hash-report".into(),
        },
    )
    .await
    .unwrap();
    let resp = app
        .clone()
        .oneshot(get("/api/moderation/reports", &mod_token))
        .await
        .unwrap();
    let reports: Vec<wire::ModerationReport> = read_json(resp).await;
    assert!(reports.is_empty());
    let resp = app
        .clone()
        .oneshot(get("/api/moderation/reports", &admin_token))
        .await
        .unwrap();
    let reports: Vec<wire::ModerationReport> = read_json(resp).await;
    assert_eq!(reports.len(), 1);
    for path in ["promote", "dismiss"] {
        let body: serde_json::Value = if path == "promote" {
            serde_json::json!({ "reason": "no" })
        } else {
            serde_json::json!({})
        };
        let resp = app
            .clone()
            .oneshot(post(
                &format!("/api/moderation/reports/{}/{path}", report_b.id),
                &mod_token,
                &body,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
    }

    // Complaints name the server in the query / body.
    let resp = app
        .clone()
        .oneshot(get(
            &format!("/api/moderation/complaints?serverConfigId={server_b}&virtualServerId=1"),
            &mod_token,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = app
        .clone()
        .oneshot(post(
            "/api/moderation/complaints/resolve",
            &mod_token,
            &wire::ResolveComplaintRequest {
                server_config_id: server_b,
                virtual_server_id: 1,
                tcldbid: 5,
                fcldbid: Some(3),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Admin can still promote B's report.
    let resp = app
        .oneshot(post(
            &format!("/api/moderation/reports/{}/promote", report_b.id),
            &admin_token,
            &wire::PromoteReportRequest {
                reason: "verified".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}
