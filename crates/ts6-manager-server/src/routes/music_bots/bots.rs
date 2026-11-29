//! `/music-bots` — CRUD + lifecycle + SSE event stream
//! (PURA-117 / PURA-123 WS-5).

use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use futures::stream::{Stream, StreamExt};
use music_bot::{
    BotCommand, BotConfig, BotEvent as DomainBotEvent, BotState as DomainBotState, DisconnectKind,
};
use tokio_stream::wrappers::BroadcastStream;
use tracing::{error, info, warn};
use ts6_manager_shared::music_bots as wire;

use crate::app_state::AppState;
use crate::auth::extractors::{RequireAuth, RequireAuthOrQueryToken, RequireModerator};
use crate::repos::server_connections::{self, ServerConnection};
use crate::routes::control::{access, audit};
use crate::routes::music_bots::convert::{bot_id_to_wire, bot_state_to_wire, track_to_wire};
use crate::routes::music_bots::{
    internal, map_music_runtime_error, not_found, translate_send_error, translate_store_error,
    validation,
};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/music-bots", get(list).post(create))
        .route("/api/music-bots/{id}", get(detail).delete(shutdown))
        .route("/api/music-bots/{id}/connect", post(connect))
        .route("/api/music-bots/{id}/disconnect", post(disconnect))
        .route("/api/music-bots/{id}/join", post(join))
        .route("/api/music-bots/{id}/leave", post(leave))
        .route("/api/music-bots/{id}/events", get(events_sse))
        .route(
            "/api/music-bots/{id}/command-policy",
            get(get_command_policy).put(put_command_policy),
        )
}

/// `GET /api/music-bots/{id}/command-policy` — who may use this bot's
/// chat control commands. The stored value, or the default when none is
/// stored (`isDefault: true`). Same visibility as the detail route.
async fn get_command_policy(
    State(state): State<AppState>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<u64>,
) -> Result<Json<wire::ChatCommandPolicyResponse>, Response> {
    let infos = state
        .music_bots
        .supervisor
        .list()
        .await
        .map_err(map_music_runtime_error)?;
    let info = infos
        .into_iter()
        .find(|i| i.id == music_bot::BotId(id))
        .ok_or_else(|| not_found("bot not found"))?;
    if bot_visibility(&state, &user, &info.server_addr)
        .await?
        .is_none()
    {
        return Err(not_found("bot not found"));
    }
    let stored = crate::repos::music_bot_runtime::get(&state.db, id as i64)
        .await
        .map_err(|err| {
            error!(bot = id, ?err, "command policy read failed");
            internal("command policy read failed")
        })?
        .and_then(|row| row.command_policy());
    Ok(Json(wire::ChatCommandPolicyResponse {
        bot_id: wire::BotId(id),
        is_default: stored.is_none(),
        policy: stored.unwrap_or_default(),
    }))
}

/// `PUT /api/music-bots/{id}/command-policy` — replace the policy. Body
/// is the policy itself, e.g. `{"mode":"groups","serverGroupIds":[6]}`.
/// Stored first (so it survives a restart), then applied to the live
/// bot and its server's summon clients without a reconnect. The panel's
/// own controls are never gated, so no value locks an admin out.
async fn put_command_policy(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Path(id): Path<u64>,
    Json(policy): Json<wire::ChatCommandPolicy>,
) -> Result<Json<wire::ChatCommandPolicyResponse>, Response> {
    let started = Instant::now();
    let policy = policy.normalized().map_err(|msg| validation(&msg))?;
    let binding = require_bot_write(&state, &user, id).await?;
    let stored = crate::repos::music_bot_runtime::set_command_policy(&state.db, id as i64, &policy)
        .await
        .map_err(|err| {
            error!(bot = id, ?err, "command policy write failed");
            internal("command policy write failed")
        })?;
    if !stored {
        // The bot runs but was never persisted (its create-time write
        // failed). Apply live anyway; it reverts on the next restart.
        warn!(
            bot = id,
            "music bot has no stored row; command policy applies until restart"
        );
    }
    state
        .music_bots
        .supervisor
        .send(
            music_bot::BotId(id),
            BotCommand::SetCommandPolicy(policy.clone()),
        )
        .await
        .map_err(translate_send_error)?;
    let detail = serde_json::to_string(&policy).unwrap_or_default();
    audit::AuditEntry::success(
        binding.as_ref().map(|server| server.id).unwrap_or(0),
        0,
        user.id,
        &user.username,
        "music_bot.command_policy",
        Some(id as i64),
        &detail,
        started.elapsed(),
    )
    .emit();
    info!(bot = id, policy = %detail, "music-bot chat command policy set");
    Ok(Json(wire::ChatCommandPolicyResponse {
        bot_id: wire::BotId(id),
        policy,
        is_default: false,
    }))
}

async fn list(
    State(state): State<AppState>,
    RequireAuth(user): RequireAuth,
) -> Result<Json<Vec<wire::MusicBotSummary>>, Response> {
    let supervisor = &state.music_bots.supervisor;
    let infos = supervisor.list().await.map_err(map_music_runtime_error)?;
    // One `server_connection` scan for the whole list, not one per bot
    // (load-test §4.9: 8 ms with 3 bots).
    let servers = if infos.is_empty() {
        Vec::new()
    } else {
        load_servers(&state).await?
    };
    let mut out = Vec::with_capacity(infos.len());
    for info in infos {
        let Some(orphaned) = bot_visibility_in(&state, &user, &servers, &info.server_addr).await?
        else {
            continue;
        };
        let liveness = state.music_bots.liveness.snapshot(info.id).await;
        out.push(wire::MusicBotSummary {
            id: bot_id_to_wire(info.id),
            name: info.name,
            server_addr: info.server_addr,
            state: bot_state_to_wire(liveness.state, liveness.now_playing.is_some()),
            now_playing: liveness.now_playing.as_ref().map(track_to_wire),
            now_playing_elapsed_secs: liveness
                .now_playing
                .as_ref()
                .and(liveness.now_playing_elapsed_secs),
            last_error: liveness.last_error.clone(),
            orphaned,
        });
    }
    out.sort_by_key(|b| b.id);
    Ok(Json(out))
}

async fn detail(
    State(state): State<AppState>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<u64>,
) -> Result<Json<wire::MusicBotDetail>, Response> {
    let bot = music_bot::BotId(id);
    // Look the bot up in the supervisor's list — `subscribe` returns
    // `None` for a bot that was never spawned, but we want to 404 on a
    // detail GET specifically.
    let infos = state
        .music_bots
        .supervisor
        .list()
        .await
        .map_err(map_music_runtime_error)?;
    let info = infos
        .into_iter()
        .find(|i| i.id == bot)
        .ok_or_else(|| not_found("bot not found"))?;
    let Some(orphaned) = bot_visibility(&state, &user, &info.server_addr).await? else {
        return Err(not_found("bot not found"));
    };
    let liveness = state.music_bots.liveness.snapshot(bot).await;
    let queue = match state.music_bots.supervisor.queue_peek(bot).await {
        Ok(queue) => queue,
        Err(err) if err.is_unauthorized() => return Err(translate_store_error(err)),
        Err(_) => Vec::new(),
    };
    Ok(Json(wire::MusicBotDetail {
        id: bot_id_to_wire(bot),
        name: info.name,
        server_addr: info.server_addr,
        state: bot_state_to_wire(liveness.state, liveness.now_playing.is_some()),
        now_playing: liveness.now_playing.as_ref().map(track_to_wire),
        now_playing_elapsed_secs: liveness
            .now_playing
            .as_ref()
            .and(liveness.now_playing_elapsed_secs),
        queue: queue.iter().map(track_to_wire).collect(),
        channel_id: liveness.channel_id,
        last_error: liveness.last_error.clone(),
        // THE-927 — the resolving pill is an SSE-only animation; the cold
        // detail snapshot never claims one is in flight. Subscribers
        // light it from a live `BotEventWire::Resolving`.
        resolving_query: None,
        resolving_retrying: false,
        orphaned,
    }))
}

async fn create(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Json(req): Json<wire::CreateBotRequest>,
) -> Result<(StatusCode, Json<wire::MusicBotSummary>), Response> {
    if req.name.trim().is_empty() {
        return Err(validation("name must not be empty"));
    }
    // Client `identityPath` is ignored. The file is always allocated
    // under the server's identity directory.
    let _ = req.identity_path;
    let _server = require_server_write(&state, &user, &req.server_addr).await?;

    // Allocate an id BEFORE deciding the identity path so the default
    // path embeds the (eventual) bot id and stays unique across
    // simultaneously-spawned bots without auto-rename ceremony.
    let supervisor = &state.music_bots.supervisor;
    let dir = state.music_bots.identity_dir.as_ref();
    // Best-effort dir creation. If it fails (eg. permissions), the
    // first connect attempt surfaces the I/O error via
    // `BotEvent::Error::Connection` — no need to abort the create.
    let _ = std::fs::create_dir_all(dir);
    let identity_path = dir.join(format!(
        "bot-{}.identity",
        supervisor
            .next_id_hint()
            .await
            .map_err(map_music_runtime_error)?
    ));

    // `auto_connect` is omittable on the wire; `BotConfig` defaults it
    // to `true`, so an absent field resolves to the same value.
    let auto_connect = req.auto_connect.unwrap_or(true);
    let identity_path_str = identity_path.to_string_lossy().into_owned();

    let mut config = BotConfig::new(req.name.clone(), identity_path);
    config = config.with_server_addr(req.server_addr.clone());
    config = config.with_auto_connect(auto_connect);

    // The save lock covers the stored-cap read and the push, so a save
    // in flight cannot change the row between them. A push error is not
    // proof the process rejected the number. This reads until a read
    // succeeds and, when the process holds a number, writes it before
    // create returns. Dropping the handler does not cancel that write
    // or release the lock first.
    let mut push = super::summon::PushCapGuard::acquire(&state, &req.server_addr).await;
    let summon_cap = super::summon::cap_for_push(&state, &req.server_addr).await;
    let summon_home = super::summon::home_for_push(&state, &req.server_addr).await;
    let spawned = supervisor
        .spawn_with_summon_cap(
            config,
            state.yt_cookie.clone(),
            state.yt_api_key.clone(),
            summon_cap,
            summon_home,
        )
        .await;
    push.finish().await;
    let id = spawned.map_err(map_music_runtime_error)?;
    state.music_bots.watch(id).await;

    // PURA-357 — persist the bot's runtime config so it survives a
    // process restart / image upgrade (the `kube down` / `kube play`
    // cycle a deploy performs). Best-effort: the bot is already live
    // this session, so a DB hiccup must not fail the create — but it is
    // logged at `warn` because the bot will not be rehydrated next boot.
    if let Err(err) = crate::repos::music_bot_runtime::upsert(
        &state.db,
        id.0 as i64,
        &req.name,
        &req.server_addr,
        &identity_path_str,
        auto_connect,
    )
    .await
    {
        warn!(bot = %id, ?err, "failed to persist music-bot config — bot will not survive a restart");
    }

    info!(bot = %id, name = %req.name, "music-bot created");

    let liveness = state.music_bots.liveness.snapshot(id).await;
    Ok((
        StatusCode::CREATED,
        Json(wire::MusicBotSummary {
            id: bot_id_to_wire(id),
            name: req.name,
            server_addr: req.server_addr,
            state: bot_state_to_wire(liveness.state, liveness.now_playing.is_some()),
            now_playing: liveness.now_playing.as_ref().map(track_to_wire),
            now_playing_elapsed_secs: liveness
                .now_playing
                .as_ref()
                .and(liveness.now_playing_elapsed_secs),
            last_error: liveness.last_error.clone(),
            orphaned: false,
        }),
    ))
}

async fn shutdown(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Path(id): Path<u64>,
) -> Result<StatusCode, Response> {
    let started = Instant::now();
    let binding = require_bot_write(&state, &user, id).await?;
    let bot = music_bot::BotId(id);
    state
        .music_bots
        .supervisor
        .shutdown_bot(bot)
        .await
        .map_err(translate_send_error)?;
    let orphaned = binding.is_none();
    audit::AuditEntry::success(
        binding.as_ref().map(|server| server.id).unwrap_or(0),
        0,
        user.id,
        &user.username,
        "music_bot.shutdown",
        Some(id as i64),
        if orphaned {
            "orphaned=true"
        } else {
            "orphaned=false"
        },
        started.elapsed(),
    )
    .emit();

    // PURA-357 — drop the persisted config so a deleted bot does not
    // come back on the next boot. Best-effort: the bot is already torn
    // down, so a DB error here is logged rather than surfaced.
    if let Err(err) = crate::repos::music_bot_runtime::delete(&state.db, id as i64).await {
        warn!(bot = %bot, ?err, "failed to remove persisted music-bot config");
    }

    Ok(StatusCode::NO_CONTENT)
}

async fn connect(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Path(id): Path<u64>,
) -> Result<StatusCode, Response> {
    require_bot_write(&state, &user, id).await?;
    state
        .music_bots
        .supervisor
        .send(music_bot::BotId(id), BotCommand::Connect)
        .await
        .map_err(translate_send_error)?;
    Ok(StatusCode::ACCEPTED)
}

async fn disconnect(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Path(id): Path<u64>,
) -> Result<StatusCode, Response> {
    require_bot_write(&state, &user, id).await?;
    state
        .music_bots
        .supervisor
        .send(music_bot::BotId(id), BotCommand::Disconnect)
        .await
        .map_err(translate_send_error)?;
    Ok(StatusCode::ACCEPTED)
}

async fn join(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Path(id): Path<u64>,
    Json(req): Json<wire::JoinChannelRequest>,
) -> Result<StatusCode, Response> {
    require_bot_write(&state, &user, id).await?;
    state
        .music_bots
        .supervisor
        .send(
            music_bot::BotId(id),
            BotCommand::JoinChannel(req.channel_id),
        )
        .await
        .map_err(translate_send_error)?;
    Ok(StatusCode::ACCEPTED)
}

async fn leave(
    State(state): State<AppState>,
    RequireModerator(user): RequireModerator,
    Path(id): Path<u64>,
) -> Result<StatusCode, Response> {
    require_bot_write(&state, &user, id).await?;
    state
        .music_bots
        .supervisor
        .send(music_bot::BotId(id), BotCommand::LeaveChannel)
        .await
        .map_err(translate_send_error)?;
    Ok(StatusCode::ACCEPTED)
}

async fn events_sse(
    State(state): State<AppState>,
    // EventSource cannot set Authorization headers. Accept Bearer *or*
    // `?token=<access_jwt>` via the same path as `/api/ws?token=…`.
    RequireAuthOrQueryToken(user): RequireAuthOrQueryToken,
    Path(id): Path<u64>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, Response> {
    let bot = music_bot::BotId(id);
    let infos = state
        .music_bots
        .supervisor
        .list()
        .await
        .map_err(map_music_runtime_error)?;
    let info = infos
        .into_iter()
        .find(|i| i.id == bot)
        .ok_or_else(|| not_found("bot not found"))?;
    if bot_visibility(&state, &user, &info.server_addr)
        .await?
        .is_none()
    {
        return Err(not_found("bot not found"));
    }
    let rx = match state.music_bots.supervisor.subscribe(bot).await {
        Ok(Some(rx)) => rx,
        Ok(None) => return Err(not_found("bot not found")),
        Err(err) => return Err(map_music_runtime_error(err)),
    };
    let stream = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            Ok(ev) => match wire_event(&ev) {
                Some(wire) => match serde_json::to_string(&wire) {
                    Ok(json) => Some(Ok(Event::default().data(json))),
                    Err(err) => {
                        warn!(?err, "failed to serialise BotEvent for SSE");
                        None
                    }
                },
                None => None,
            },
            // Lagged subscribers are dropped silently — the FE refetches
            // the full bot detail on lag.
            Err(_) => None,
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// Host of a `host:port` or `[ipv6]:port` voice address.
///
/// Rejects URLs, userinfo, and a zero port. The host is what a
/// `server_connection` row is matched on — the voice port lives on the
/// bot, not the connection row.
#[allow(clippy::result_large_err)]
fn parse_voice_host(server_addr: &str) -> Result<String, Response> {
    let addr = server_addr.trim();
    if addr.is_empty() || addr.contains(['/', '@', ' ', '\\', '?', '#']) || addr.contains("://") {
        return Err(validation("serverAddr must be host:port"));
    }
    let (host, port) = if let Some(rest) = addr.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else {
            return Err(validation("serverAddr host is invalid"));
        };
        let port = if after.is_empty() {
            None
        } else {
            let Some(port_str) = after.strip_prefix(':') else {
                return Err(validation("serverAddr must be host:port"));
            };
            Some(
                port_str
                    .parse::<u16>()
                    .map_err(|_| validation("serverAddr port is invalid"))?,
            )
        };
        (host.to_string(), port)
    } else if let Some((host, port_str)) = addr.rsplit_once(':')
        && !host.is_empty()
        && !host.contains(':')
    {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| validation("serverAddr port is invalid"))?;
        (host.to_string(), Some(port))
    } else if addr.contains(':') {
        return Err(validation("serverAddr host is invalid"));
    } else {
        (addr.to_string(), None)
    };
    if port == Some(0) {
        return Err(validation("serverAddr port is invalid"));
    }
    url::Host::parse(&host).map_err(|_| validation("serverAddr host is invalid"))?;
    Ok(host)
}

fn hosts_equal(configured: &str, parsed: &str) -> bool {
    configured
        .trim()
        .trim_matches(['[', ']'])
        .eq_ignore_ascii_case(parsed)
}

pub(super) async fn server_for_addr(
    state: &AppState,
    server_addr: &str,
) -> Result<ServerConnection, Response> {
    let host = parse_voice_host(server_addr)?;
    let rows = server_connections::list(&state.db).await.map_err(|e| {
        error!(error = %e, "music-bot server lookup failed");
        internal("server lookup failed")
    })?;
    rows.into_iter()
        .find(|row| row.enabled && hosts_equal(&row.host, &host))
        .ok_or_else(|| validation("serverAddr does not match a configured server"))
}

pub(super) async fn require_server_write(
    state: &AppState,
    user: &crate::auth::extractors::AuthUser,
    server_addr: &str,
) -> Result<ServerConnection, Response> {
    let server = server_for_addr(state, server_addr).await?;
    access::check_write(state, user, server.id).await
}

/// How a bot address lines up with enabled `server_connection` rows.
enum AddrMatch {
    /// Enabled row whose host equals the voice address host.
    /// Boxed so the unbound variant does not carry a 376-byte row.
    Server(Box<ServerConnection>),
    /// No enabled server, or the address is not `host:port`. Admins may
    /// still see and stop the bot; everyone else must not.
    Unbound,
}

async fn load_servers(state: &AppState) -> Result<Vec<ServerConnection>, Response> {
    server_connections::list(&state.db).await.map_err(|e| {
        error!(error = %e, "music-bot server lookup failed");
        internal("server lookup failed")
    })
}

async fn match_addr(state: &AppState, server_addr: &str) -> Result<AddrMatch, Response> {
    let rows = load_servers(state).await?;
    Ok(match_addr_in(&rows, server_addr))
}

/// [`match_addr`] against rows the caller already loaded, so a handler
/// that resolves many bots (`GET /api/music-bots`) scans
/// `server_connection` once per request instead of once per bot.
fn match_addr_in(rows: &[ServerConnection], server_addr: &str) -> AddrMatch {
    let host = match parse_voice_host(server_addr) {
        Ok(host) => host,
        Err(_) => return AddrMatch::Unbound,
    };
    match rows
        .iter()
        .find(|row| row.enabled && hosts_equal(&row.host, &host))
    {
        Some(server) => AddrMatch::Server(Box::new(server.clone())),
        None => AddrMatch::Unbound,
    }
}

/// `Some(orphaned)` when the caller may see a bot bound to `server_addr`.
/// `None` hides the bot (list skip, detail/SSE 404) so a non-admin learns
/// nothing about a bot they cannot read — including one whose address
/// matches no enabled server. A database failure is returned so the
/// handler can answer 500.
pub(super) async fn bot_visibility(
    state: &AppState,
    user: &crate::auth::extractors::AuthUser,
    server_addr: &str,
) -> Result<Option<bool>, Response> {
    let rows = load_servers(state).await?;
    bot_visibility_in(state, user, &rows, server_addr).await
}

/// [`bot_visibility`] against preloaded `server_connection` rows.
async fn bot_visibility_in(
    state: &AppState,
    user: &crate::auth::extractors::AuthUser,
    rows: &[ServerConnection],
    server_addr: &str,
) -> Result<Option<bool>, Response> {
    match match_addr_in(rows, server_addr) {
        AddrMatch::Unbound => Ok(if user.is_admin() { Some(true) } else { None }),
        AddrMatch::Server(server) => {
            if user.is_admin() {
                return Ok(Some(false));
            }
            match access::check_read(state, user, server.id).await {
                Ok(_) => Ok(Some(false)),
                Err(resp)
                    if resp.status() == StatusCode::FORBIDDEN
                        || resp.status() == StatusCode::NOT_FOUND =>
                {
                    Ok(None)
                }
                Err(resp) => Err(resp),
            }
        }
    }
}

/// `Ok(None)` is an admin stop of an unbound bot. `Ok(Some)` is the
/// usual server write check. Non-admins get 404 for an unbound bot so
/// the response does not confirm it exists.
async fn require_bot_write(
    state: &AppState,
    user: &crate::auth::extractors::AuthUser,
    id: u64,
) -> Result<Option<ServerConnection>, Response> {
    let infos = state
        .music_bots
        .supervisor
        .list()
        .await
        .map_err(map_music_runtime_error)?;
    let info = infos
        .into_iter()
        .find(|i| i.id == music_bot::BotId(id))
        .ok_or_else(|| not_found("bot not found"))?;
    match match_addr(state, &info.server_addr).await? {
        AddrMatch::Server(server) => {
            access::check_write(state, user, server.id).await?;
            Ok(Some(*server))
        }
        AddrMatch::Unbound => {
            if user.is_admin() {
                Ok(None)
            } else {
                Err(not_found("bot not found"))
            }
        }
    }
}

/// Map a `music_bot::BotEvent` onto the wire `BotEventWire` projection.
/// Returns `None` for variants that don't translate to a wire event
/// (currently a placeholder — every variant maps).
fn wire_event(ev: &DomainBotEvent) -> Option<wire::BotEventWire> {
    Some(match ev {
        DomainBotEvent::StateChanged { from, to } => wire::BotEventWire::StateChanged {
            from: state_simple(*from),
            to: state_simple(*to),
        },
        DomainBotEvent::Connected {
            client_id,
            default_channel,
        } => wire::BotEventWire::Connected {
            client_id: *client_id,
            default_channel: *default_channel,
        },
        DomainBotEvent::Disconnected { kind, reason } => wire::BotEventWire::Disconnected {
            kind: match kind {
                DisconnectKind::Clean => "clean".into(),
                DisconnectKind::Dropped => "dropped".into(),
                DisconnectKind::ShutdownRequested => "shutdown_requested".into(),
            },
            reason: reason.clone(),
        },
        DomainBotEvent::JoinedChannel { channel_id } => wire::BotEventWire::JoinedChannel {
            channel_id: *channel_id,
        },
        DomainBotEvent::LeftChannel => wire::BotEventWire::LeftChannel,
        DomainBotEvent::QueueChanged { len, current } => wire::BotEventWire::QueueChanged {
            len: *len,
            current: current.as_ref().map(track_to_wire),
        },
        DomainBotEvent::NowPlaying(track) => wire::BotEventWire::NowPlaying {
            track: track_to_wire(track),
        },
        DomainBotEvent::QueueEmpty => wire::BotEventWire::QueueEmpty,
        DomainBotEvent::AudioFinished { reason } => wire::BotEventWire::AudioFinished {
            reason: reason.clone(),
        },
        // PURA-347 — playback-progress tick forwarded verbatim; the FE
        // reduces it into the now-playing progress bar.
        DomainBotEvent::Progress { elapsed_secs } => wire::BotEventWire::Progress {
            elapsed_secs: *elapsed_secs,
        },
        DomainBotEvent::PlaylistChanged(name) => wire::BotEventWire::PlaylistChanged {
            name: name.0.clone(),
        },
        DomainBotEvent::LibraryChanged => wire::BotEventWire::LibraryChanged,
        // THE-927 — surface the in-flight YouTube resolve to the FE so the
        // 17 s wait reads as in-progress instead of broken.
        DomainBotEvent::Resolving { query, retrying } => wire::BotEventWire::Resolving {
            query: query.clone(),
            retrying: *retrying,
        },
        DomainBotEvent::FirstFrameOnWire => wire::BotEventWire::FirstFrameOnWire,
        DomainBotEvent::Error(err) => wire::BotEventWire::Error {
            message: err.to_string(),
        },
    })
}

/// `bot_state_to_wire` synthesises `Playing`; the SSE stream's
/// `StateChanged` event reports the underlying FSM transition verbatim
/// because subscribers wire their own derivation off `now_playing`. This
/// helper drops the `Playing` synthesis so the `from`/`to` pair always
/// reflects the FSM exactly.
fn state_simple(state: DomainBotState) -> wire::BotState {
    match state {
        DomainBotState::Disconnected => wire::BotState::Disconnected,
        DomainBotState::Connecting => wire::BotState::Connecting,
        DomainBotState::Connected => wire::BotState::Connected,
        DomainBotState::InChannel => wire::BotState::InChannel,
        DomainBotState::Disconnecting => wire::BotState::Disconnecting,
    }
}
