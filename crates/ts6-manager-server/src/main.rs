// PURA-17 — single crate compiles to two flavours:
//
// - `--features server` (default) → native binary; axum router, SurrealDB,
//   `/api/auth` surface. Boots `tokio::main` and serves the SPA via
//   `serve_dioxus_application`.
// - `--features web`               → `wasm32-unknown-unknown`; `dioxus::launch`
//   hydrates `ui::App` in the browser.
//
// `dx-CLI` toggles these automatically. `cargo run` keeps working because
// `default = ["server"]`.

#[cfg(feature = "server")]
mod activity;
#[cfg(feature = "server")]
mod app_state;
#[cfg(feature = "server")]
mod audit;
#[cfg(feature = "server")]
mod auth;
#[cfg(feature = "server")]
mod bug_reports;
mod client;
#[cfg(feature = "server")]
mod config;
#[cfg(feature = "server")]
mod control;
#[cfg(feature = "server")]
mod crypto;
#[cfg(feature = "server")]
mod db;
#[cfg(feature = "server")]
mod flow;
#[cfg(feature = "server")]
mod logging;
#[cfg(feature = "server")]
mod music_bots;
#[cfg(feature = "server")]
mod music_runtime;
#[cfg(feature = "server")]
mod repos;
#[cfg(feature = "server")]
mod routes;
#[cfg(feature = "server")]
mod shutdown;
#[cfg(feature = "server")]
mod sshbridge;
mod ui;
#[cfg(feature = "server")]
mod web;
#[cfg(feature = "server")]
mod webquery;
#[cfg(feature = "server")]
mod widgets;
#[cfg(feature = "server")]
mod ws;

#[cfg(feature = "web")]
fn main() {
    // Browser entry point. The dx-CLI bundle wraps this in a wasm-bindgen
    // export so the generated index.html script can call it during hydration.
    dioxus::launch(ui::App);
}

#[cfg(feature = "server")]
mod server_entry {
    use anyhow::Context;
    use axum::{Json, Router, routing::get};
    use dioxus_server::{DioxusRouterExt, ServeConfig};
    use std::future::IntoFuture;
    use std::net::SocketAddr;
    use ts6_manager_shared::health::{Health, HealthStatus};

    use crate::config::Config;
    use crate::{app_state, auth, db, logging, routes, ui, web, webquery, widgets};

    async fn health() -> Json<Health> {
        Json(Health {
            status: HealthStatus::Ok,
        })
    }

    /// CLI subcommands accepted by the `ts6-manager-server` binary. The
    /// default (no args) is `serve`. PURA-10 adds `migrate` so operators
    /// can apply SurrealDB schema migrations without booting the HTTP listener.
    enum Subcommand {
        Serve,
        Migrate,
    }

    fn parse_subcommand() -> anyhow::Result<Subcommand> {
        let mut args = std::env::args().skip(1);
        match args.next().as_deref() {
            None | Some("serve") => Ok(Subcommand::Serve),
            Some("migrate") => Ok(Subcommand::Migrate),
            Some(other) => Err(anyhow::anyhow!(
                "unknown subcommand `{other}`; expected `serve` or `migrate`"
            )),
        }
    }

    pub async fn run() -> anyhow::Result<()> {
        let cfg = Config::load()?;
        logging::init(&cfg);
        cfg.log_hardening_summary();

        // Phase 1 SECURITY: derive the AES-256-GCM key once at boot.
        crate::crypto::init(&cfg.encryption_key);

        match parse_subcommand()? {
            Subcommand::Migrate => run_migrate(&cfg).await,
            Subcommand::Serve => run_serve(cfg).await,
        }
    }

    async fn run_migrate(cfg: &Config) -> anyhow::Result<()> {
        let database = db::connect(cfg).await?;
        let report = db::migrations::run(&database).await?;
        tracing::info!(
            applied = ?report.applied,
            skipped = ?report.skipped,
            "migrations complete"
        );
        Ok(())
    }

    async fn run_serve(cfg: Config) -> anyhow::Result<()> {
        // Apply migrations before opening the REST listener (spec §4.4: refuse
        // to start if any migration fails).
        let database = db::connect(&cfg).await?;
        let report = db::migrations::run(&database).await?;
        tracing::info!(
            applied = ?report.applied,
            skipped = ?report.skipped,
            "migrations applied at boot"
        );

        // PURA-226 — boot-time refresh-token volume sanity check. The board
        // reports repeat involuntary sign-outs in the deployed image; one
        // of the four candidate failure modes is "the panel container lost
        // its DB volume on restart, so every operator's still-valid refresh
        // row is gone." We can't tell whose refresh rows ought to be alive
        // (the SPA holds the bearer client-side), but we CAN warn when
        // enabled users > 0 and live refresh rows = 0 — that combination
        // means every authenticated operator will bounce to `/login` on
        // their next call. Best-effort: failure here doesn't gate startup.
        match crate::repos::refresh_tokens::boot_snapshot(&database).await {
            Ok(snap) => match crate::repos::users::count(&database).await {
                Ok(user_count) => {
                    if user_count > 0 && snap.total == 0 {
                        tracing::warn!(
                            enabled_users = user_count,
                            refresh_tokens = snap.total,
                            "no live refresh tokens at boot \u{2014} if operators report \
                             repeat involuntary sign-outs, suspect ephemeral DB volume; \
                             see docs/auth.md §debug-knob"
                        );
                    } else {
                        tracing::info!(
                            users = user_count,
                            refresh_tokens = snap.total,
                            distinct_users_with_tokens = snap.distinct_users,
                            "refresh-token volume snapshot at boot"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "boot refresh-token sanity check: user count query failed");
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "boot refresh-token sanity check: snapshot query failed");
            }
        }

        // PURA-79 R1/R6: hourly best-effort sweep that prunes
        // `ssh_audit_log` per the operator-set retention policy. Spawned
        // after migrations so the seeded `app_setting:ssh_audit_retention_days`
        // row exists; bound to the same `Database` arc as the rest of the
        // app so a shutdown of the runtime tears it down with everything else.
        crate::sshbridge::retention::spawn_sweep(database.clone());

        // PURA-228 / PURA-236: companion hourly sweep for `admin_audit_log`
        // — TTL prune + the 100k row-cap defence (audit-shape.md §3.4). A
        // distinct task from the SSH sweep for blast-radius isolation.
        // Spawned after migrations so the seeded
        // `app_setting:admin_audit_retention_days` row exists.
        crate::audit::retention::spawn_sweep(database.clone());

        // Graceful shutdown (see `crate::shutdown`). Signal handlers go in
        // first so a SIGTERM during boot is not the default kill. Anything
        // that must run before exit registers a hook on `shutdown`:
        // `shutdown.after_drain(name, timeout, || async { .. })` for work
        // that has to see the last requests (flushing buffered writes),
        // `shutdown.on_signal(..)` for slow independent teardown.
        let shutdown = crate::shutdown::Shutdown::new();
        crate::shutdown::listen_for_signals(shutdown.clone())?;

        let serve_cfg = ServeConfig::new();
        let state = app_state::AppState::from_config(&cfg, database.clone());

        // Coalesced `lastSeenAt` / `lastLoginAt` writes (load-test §4.4,
        // §4.9): handlers record into memory and this task writes them in
        // one transaction per `ACTIVITY_FLUSH_INTERVAL`. The final flush
        // is an after-drain shutdown hook, so updates recorded by the last
        // in-flight requests are written before exit.
        state.activity.spawn_flusher(database.clone());
        state
            .activity
            .flush_on_shutdown(&shutdown, database.clone());

        // PURA-223 — if a previous run uploaded a cookie via the UI, the
        // path was persisted to `app_setting:yt_cookie_path`. Prefer that
        // over the env-var-sourced boot value so UI uploads survive restarts.
        if let Ok(Some(row)) = crate::repos::app_settings::get(&database, "yt_cookie_path").await {
            let db_path = std::path::PathBuf::from(&row.value);
            if db_path.exists() {
                *state.yt_cookie.write().unwrap_or_else(|e| e.into_inner()) = Some(db_path);
            }
        }

        // THE-948 — if a previous run saved a YouTube API key via the UI,
        // it was persisted to `app_setting:youtube_api_key`. Prefer that
        // over the `YOUTUBE_API_KEY` env seed so UI changes survive restarts.
        if let Ok(Some(row)) = crate::repos::app_settings::get(&database, "youtube_api_key").await
            && !row.value.is_empty()
        {
            *state.yt_api_key.write().unwrap_or_else(|e| e.into_inner()) = Some(row.value);
        }

        // PURA-359 — warm yt-dlp only when this process owns the send
        // loop. Contabo kube sets MUSIC_RUNTIME_URL; the music unit
        // warms the resolver so fullstack (Axum/Surreal/Scuffed) never
        // runs a second decode/send path.
        if !state.music_bots.supervisor.is_remote() {
            // In-process send loop. The split music unit installs this
            // itself from its own `MUSIC_DIR`.
            music_bot::install_music_dir(state.music_dir.clone());
            music_bot::warm_resolver();
            // The bots and summon clients live in this process: disconnect
            // them on the signal, in parallel with the HTTP drain, and
            // stop the yt-dlp resolver once nothing can ask it for a song.
            let music = state.music_bots.supervisor.clone();
            shutdown.on_signal("music-clients", MUSIC_CLIENTS_STOP, move || async move {
                let _ = music.shutdown_local_clients(MUSIC_PER_CLIENT).await;
            });
            shutdown.after_drain("yt-resolver", RESOLVER_STOP, || {
                music_bot::shutdown_resolver(RESOLVER_STOP)
            });
            state.music_bots.supervisor.enable_local_quiet_sessions(
                state.data_dir.join("quiet-identities"),
                state.yt_cookie.clone(),
                state.yt_api_key.clone(),
            );
        } else {
            if !state.music_bots.supervisor.wait_until_healthy(30).await {
                tracing::warn!(
                    "MUSIC_RUNTIME_URL is set but ts6-manager-music /health did not succeed — \
                     bot lifecycle will 5xx until the music unit is up"
                );
            }
            let cookie = state
                .yt_cookie
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let key = state
                .yt_api_key
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            state
                .music_bots
                .supervisor
                .sync_settings(Some(cookie), Some(key))
                .await;
        }

        // PURA-357 — rehydrate persisted music bots. WS-5 (PURA-123)
        // shipped the music-bot supervisor as in-memory only, so every
        // configured bot vanished on the process restart an image
        // upgrade performs (`podman kube down` / `kube play`). Bot
        // config is now persisted to `music_bot_runtime`; re-spawn each
        // bot here under its original id — after the `yt_cookie` load
        // above so rehydrated actors see the operator's cookie — so
        // REST / FE references and chat-bridge wiring survive the
        // restart. Best-effort: a rehydration failure must not gate
        // startup, and an `auto_connect=false` bot is restored idle.
        // When MUSIC_RUNTIME_URL is set, spawn_with_id is an HTTP hop
        // to the music unit (the only send loop).
        let summon_caps = match crate::repos::music_summon_cap::list(&database).await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "summon cap lookup failed; rehydrated bots will not arm summon"
                );
                Vec::new()
            }
        };
        match crate::repos::music_bot_runtime::list(&database).await {
            Ok(rows) => {
                let count = rows.len();
                for row in rows {
                    let id = music_bot::BotId(row.id as u64);
                    let summon_cap = summon_cap_for_bot(&summon_caps, &row.serverAddr);
                    let summon_home = summon_home_for_bot(&summon_caps, &row.serverAddr);
                    // No stored policy (a row saved before command gating)
                    // runs with `DEFAULT_CHAT_COMMAND_POLICY`.
                    let command_policy = row.command_policy().unwrap_or_default();
                    let config = music_bot::BotConfig::new(
                        row.name,
                        std::path::PathBuf::from(row.identityPath),
                    )
                    .with_server_addr(row.serverAddr)
                    .with_auto_connect(row.autoConnect)
                    .with_command_policy(command_policy);
                    match state
                        .music_bots
                        .supervisor
                        .spawn_with_id_and_summon(
                            id,
                            config,
                            state.yt_cookie.clone(),
                            state.yt_api_key.clone(),
                            summon_cap,
                            summon_home,
                        )
                        .await
                    {
                        Ok(id) => state.music_bots.watch(id).await,
                        Err(err) => tracing::warn!(
                            bot = %id,
                            error = %err,
                            "rehydrate spawn failed — bot not restored this boot"
                        ),
                    }
                }
                if count > 0 {
                    tracing::info!(count, "rehydrated music bots from music_bot_runtime");
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "music-bot rehydration query failed; configured bots not restored this boot"
                );
            }
        }

        // PURA-81 — periodic dashboard tick republisher. Spawns one
        // worker per enabled `server_connection`; each pushes a
        // `dashboard:tick` envelope onto the WS hub every 5 s. The
        // handle is held in a `_`-prefixed binding so it lives for
        // the lifetime of `run_serve` — a future graceful-shutdown
        // path can take ownership and call `.shutdown().await`.
        let _dashboard_ticks =
            crate::ws::dashboard_tick::spawn(crate::ws::dashboard_tick::TickerDeps {
                db: database.clone(),
                hub: state.ws_hub.clone(),
                control: state.control.clone(),
            });

        // PURA-242 / PURA-249 — v1.1 flow engine + REST surface. The
        // engine boots before the listener opens so the boot-time
        // in-flight-run sweep and cron registration (PURA-241 engine
        // §6.1) complete first. PURA-249 swaps the `BasicDispatcher`
        // stand-in for `ProductionDispatcher`: `ts6Command` lowers onto
        // a typed `ControlBackend` call, `musicBotCommand` onto a
        // `BotCommand`, `webhookOut` onto an SSRF-gated `reqwest` POST,
        // and `logLine` keeps its behaviour. The handle is bound
        // `_flow_engine` so the `FlowEngine`'s cron + TTL tasks live for
        // the whole serve scope and abort on shutdown via its `Drop`.
        // It boots before `server_notify` so the event bridge below can
        // hand the engine handle to the notify worker (PURA-300).
        let _flow_engine = crate::flow::FlowEngine::start(crate::flow::EngineDeps::new(
            database.clone(),
            std::sync::Arc::new(crate::flow::dispatch::ProductionDispatcher::new(&state)),
        ))
        .await
        .context("flow engine boot")?;
        let flow_api_state =
            crate::flow::routes::FlowApiState::new(state.clone(), _flow_engine.handle());

        // PURA-80 — TS server-notify event source. Spawns one worker
        // per enabled SSH-controlled `server_connection`; each
        // subscribes to the SSH transport's `notify*` broadcast,
        // registers for server/channel/textserver/textchannel events,
        // and re-publishes them onto the matching WS hub topic. Held
        // as a drop-guard alongside the dashboard tick. PURA-300 — the
        // worker also bridges join/chat/move events into the flow
        // engine's automod trigger surface.
        let _server_notify =
            crate::ws::server_notify::spawn(crate::ws::server_notify::EventSourceDeps {
                db: database.clone(),
                hub: state.ws_hub.clone(),
                control: state.control.clone(),
                flow_engine: _flow_engine.handle(),
                music: state.music_bots.supervisor.clone(),
            });

        // PURA-144 (WS-6) — sidecar `/stats` poller + per-server
        // `video_sources` WS topic. Only spawned when SIDECAR_URL is
        // configured; the rest of the manager still boots when no
        // sidecar is wired up so operators can adopt video streaming
        // incrementally.
        let _video_tick = state.sidecar.as_ref().map(|sidecar| {
            crate::ws::video_source_tick::spawn(crate::ws::video_source_tick::VideoTickDeps {
                db: database.clone(),
                hub: state.ws_hub.clone(),
                sidecar: sidecar.clone(),
            })
        });

        // Phase 1 SECURITY (slice 4b): per-IP rate limit on the auth
        // surface. One bucket shared across `/login` and `/refresh` per
        // spec §6.8; hops plus TRUSTED_PROXY_CIDRS decide whether the
        // limiter keys by ConnectInfo or by the rightmost XFF entry.
        // Empty CIDRs ignore XFF even when hops is 1.
        let proxy_trust = web::proxy::ProxyTrust::from_parts(
            cfg.trusted_proxy_hops,
            cfg.trusted_proxy_cidrs.clone(),
        );
        let auth_rate_limit_state = web::rate_limit::RateLimitState {
            limiter: web::rate_limit::make_auth_limiter(),
            proxy: proxy_trust.clone(),
        };
        web::rate_limit::spawn_retain_recent(auth_rate_limit_state.limiter.clone());
        // PURA-35: dedicated limiter for `POST /api/setup/init`. Same
        // 15-req / 15-min spec §6.8 quota, but its OWN GCRA bucket map
        // — login spam can't DoS the bootstrap wizard and a stuck setup
        // retry can't DoS login (R-S5.1 from PURA-22 review).
        let setup_rate_limit_state = web::rate_limit::RateLimitState {
            limiter: web::rate_limit::make_setup_limiter(),
            proxy: proxy_trust.clone(),
        };
        web::rate_limit::spawn_retain_recent(setup_rate_limit_state.limiter.clone());

        // Phase 1 SECURITY (slice 3 + 4a + 4b): build the stateful sub-routers
        // once with state baked in so they compose as `Router<()>` with the
        // rest of the app.
        let auth_router = auth::routes::router(auth_rate_limit_state).with_state(state.clone());
        let ws_router = auth::routes::ws_router().with_state(state.clone());
        // PURA-22 SECURITY slice 5 — `/api/setup` (one-shot bootstrap) and
        // `/api/servers` (list / create with sealed-at-rest credentials). Both
        // sub-routers live under `crate::routes`; auth + RBAC checks happen
        // inside the handlers via the `RequireAuth` / `RequireAdmin`
        // extractors so we don't need a separate middleware layer here.
        let setup_router = routes::setup::router(setup_rate_limit_state).with_state(state.clone());
        let servers_router = routes::servers::router().with_state(state.clone());
        // PURA-23 — dashboard route. Lives at an absolute path under
        // `/api/servers/:configId/vs/:sid/dashboard` (spec §7.19). The
        // handler gates via `RequireServerAccess` (same `Y+access` ACL as
        // the rest of the `/api/servers/:configId/...` control surface).
        let dashboard_router = webquery::dashboard::router().with_state(state.clone());
        // PURA-71 — Phase 2 control surface (clients/channels/bans/info/logs).
        // Mounts every `/api/servers/:configId/vs/:sid/...` action route; auth
        // and per-server access checks live inside each handler.
        let control_router = routes::control::router().with_state(state.clone());
        // PURA-144 (WS-6) — `/api/video-sources` CRUD for the MoQ sidecar
        // integration. Mounted at top-level paths (not under
        // `/api/servers/.../vs/...`) so the FE-PAGES (WS-7) can list
        // every video source the operator owns in a single request.
        let video_sources_router =
            routes::control::video_sources::router().with_state(state.clone());
        // PURA-82 — `/metrics` Prometheus exposition for the WS hub.
        // Admin-JWT gated; see the route module for the auth-gate rationale.
        let metrics_router = routes::metrics::router().with_state(state.clone());
        // PURA-223 — `/api/settings/youtube-cookies` cookie-file management.
        // Admin-JWT gated so only operators can upload or delete the file.
        let settings_router = routes::settings::router().with_state(state.clone());
        // PURA-123 WS-5 — music-bot REST surface (`/api/music-bots`,
        // `/api/music-library`, `/api/playlists`, `/api/radio-stations`,
        // `/api/music-requests`). Auth via the same `RequireAuth`
        // extractor as the rest of the panel.
        let music_bots_router = routes::music_bots::router().with_state(state.clone());
        // PURA-72 (Slice A) — public widget JSON endpoint
        // (`/api/widget/{token}/data`). No authentication.
        //
        // PURA-72 Slice F adds the per-token + per-IP `governor` bucket via
        // `widget_rate_limit`, mounted as a route-layer so it lands only on
        // the API surface — the SPA `/widget/*` HTML page doesn't hit
        // upstream WebQuery and only needs the relaxed CORS / frame
        // headers, which are applied globally further down.
        let widget_rl_state = web::make_widget_rate_limit_state(
            cfg.widget_rate_limit_per_token_rpm,
            cfg.widget_rate_limit_per_ip_rpm,
            cfg.trusted_proxy_hops,
            cfg.trusted_proxy_cidrs.clone(),
        );
        web::rate_limit::spawn_retain_recent(widget_rl_state.by_token.clone());
        web::rate_limit::spawn_retain_recent(widget_rl_state.by_ip.clone());
        let widget_router = widgets::routes::router().with_state(state.clone()).layer(
            axum::middleware::from_fn_with_state(widget_rl_state, web::widget_rate_limit),
        );
        // PURA-72 Slice D ([PURA-89]) — operator widget CRUD `/api/widgets`.
        // RequireAuth for reads; RequireModerator (admin OR moderator) for
        // writes. PATCH / DELETE / regenerate-token invalidate the public
        // `widget_cache` so a rotated or deleted token 404s on the next
        // public-route call (spec §7.29 / §26.4).
        let widget_admin_router = widgets::admin::router().with_state(state.clone());
        // PURA-242 — v1.1 flow-engine REST surface (`/api/flows`, `/fire`,
        // `/runs`). Carries its own `FlowApiState` (wraps `AppState` +
        // the engine handle); `RequireAuth` / `RequireAdmin` still apply
        // via the `FromRef<FlowApiState> for AppState` impl.
        let flows_router = crate::flow::routes::router().with_state(flow_api_state);
        // PURA-235 — v1.1 admin management: `/api/users/*` CRUD + per-user
        // sessions, and `/api/audit` read. Admin-only via the `RequireAdmin`
        // extractor inside each handler.
        let users_router = routes::users::router().with_state(state.clone());
        let audit_router = routes::audit::router().with_state(state.clone());
        // PURA-286 — Phase 9.0 moderation REST surface (`/api/moderation/*`).
        let moderation_router = routes::moderation::router().with_state(state.clone());
        // PURA-307 — Phase 9.2 public report/appeal surface
        // (`/api/public/moderation/*`). Unauthenticated by design: its own
        // isolated router with per-IP / per-UID rate-limit + body-size
        // middleware baked in. `X-Forwarded-For` is trusted only from the
        // operator's configured reverse-proxy CIDR allow-list.
        let public_moderation_router =
            routes::public_moderation::router(cfg.moderation_trusted_proxy_cidrs.clone())
                .with_state(state.clone());
        routes::public_moderation::spawn_limiter_sweeps();
        // Operator bug reports (`POST /api/bug-reports`). RequireAuth;
        // GitHub sink is optional (503 when env is unset).
        let bug_reports_router = routes::bug_reports::router().with_state(state.clone());

        // PURA-17: `serve_dioxus_application` registers static assets +
        // server functions and adds a fallback that serves the dx-CLI
        // bundle's index.html — so `/login` (and every other SPA route)
        // resolves to the WASM shell. Run via `dx serve --web`, or build
        // the bundle once with `dx build --web` and start the binary with
        // `cargo run` to serve the cached artifact.
        let router: Router = Router::new()
            .route("/health", get(health))
            .nest("/api/auth", auth_router)
            // PURA-22 — first-run wizard + server CRUD (list / create).
            // Both sub-routers use absolute paths so we `merge` rather than
            // `nest` (avoids axum 0.8's strict-trailing-slash interaction
            // with the no-slash spec URIs).
            .merge(setup_router)
            .merge(servers_router)
            // Phase 1 SECURITY (slice 4a): authenticated WebSocket upgrade.
            // Per-message fan-out (TS events, bot logs, voice/video status —
            // spec §8.4) is owned by the future REST/Realtime engineer.
            .merge(ws_router)
            // PURA-23 dashboard route (spec §7.19). The handler enforces
            // JWT + per-server access via `RequireServerAccess`.
            .merge(dashboard_router)
            // PURA-71 — Phase 2 control surface.
            .merge(control_router)
            // PURA-144 (WS-6) — video-source CRUD.
            .merge(video_sources_router)
            // PURA-82 — Prometheus metrics endpoint for the WS hub.
            .merge(metrics_router)
            // PURA-223 — YouTube cookie file management.
            .merge(settings_router)
            // PURA-123 — music-bot REST surface.
            .merge(music_bots_router)
            // PURA-72 — public widget endpoints (`/api/widget/{token}/...`).
            .merge(widget_router)
            // PURA-72 Slice D ([PURA-89]) — operator widget CRUD `/api/widgets`.
            .merge(widget_admin_router)
            // PURA-242 — v1.1 flow-engine REST surface.
            .merge(flows_router)
            // PURA-235 — v1.1 admin management surface.
            .merge(users_router)
            .merge(audit_router)
            // PURA-286 — Phase 9.0 moderation surface.
            .merge(moderation_router)
            // PURA-307 — Phase 9.2 public report/appeal surface.
            .merge(public_moderation_router)
            .merge(bug_reports_router)
            .serve_dioxus_application(serve_cfg, ui::App)
            .layer(web::cors_layer(&cfg.frontend_url));
        // Music Bot bug-report seat: merge `musicBotLatency` / `logTail`
        // into `POST /api/bug-reports` when those keys are absent. Layered
        // on the finished router so it still wraps API PR #28's route
        // after that draft lands. Does not change #28's wire shape.
        let router = router.layer(axum::middleware::from_fn_with_state(
            state,
            routes::music_bots::enrich_bug_report_request,
        ));
        let router = web::security_headers_stack(cfg.node_env, proxy_trust).apply(router);
        // PURA-48 — per-request nonce-based CSP. Layered LAST so it sits
        // outermost: on the response path it runs after every inner layer,
        // and `headers_mut().insert(CSP, …)` overrides any pre-existing CSP
        // value (eg. the static one set by `security_headers_stack`).
        // Cleanup of the now-redundant static CSP is deferred while
        // PURA-49's predicate sanity-check runs on `web/headers.rs`.
        let router = router.layer(axum::middleware::from_fn(web::nonce_csp_middleware));
        // PURA-72 Slice F — widget-route response-header override. Layered
        // OUTSIDE the nonce-CSP middleware so its CSP rewrite (`frame-ancestors *`
        // on `/api/widget/*` and `/widget/*`) and `X-Frame-Options` removal
        // run last on the response path and win over the strict defaults.
        // PURA-146 WS-8 — the state carries the public MoQ relay origin so
        // the widget CSP can extend `connect-src` to allow WebTransport
        // dialing from the embedded viewer.
        let widget_csp_state = web::widget_security::WidgetCspState::from_moq_public_url(
            cfg.moq_public_url.as_deref(),
        );
        let router = router.layer(axum::middleware::from_fn_with_state(
            widget_csp_state,
            web::widget_response_headers,
        ));

        let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port)
            .parse()
            .with_context(|| {
                format!(
                    "HOST/PORT does not form a valid socket address: {}:{}",
                    cfg.host, cfg.port
                )
            })?;
        tracing::info!(
            %addr,
            trusted_proxy_hops = cfg.trusted_proxy_hops,
            "ts6-manager-server listening"
        );

        // `into_make_service_with_connect_info::<SocketAddr>()` makes the
        // peer socket address available via `ConnectInfo<SocketAddr>` — the
        // rate-limit middleware uses it as the per-IP bucket key when
        // `TRUSTED_PROXY_HOPS=0`, and as the fallback when XFF is missing
        // / malformed at higher hop counts.
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let serve = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.token().cancelled_owned())
        .into_future();
        shutdown.run(serve).await?;
        Ok(())
    }

    /// Longest wait for one music bot or summon client to send its
    /// TeamSpeak disconnect. They all run at once.
    const MUSIC_PER_CLIENT: std::time::Duration = std::time::Duration::from_secs(3);
    /// Bound on the whole `music-clients` hook (per-client wait plus slack).
    const MUSIC_CLIENTS_STOP: std::time::Duration = std::time::Duration::from_millis(3_500);
    /// Longest wait for the yt-dlp resolver to stop and remove its files.
    const RESOLVER_STOP: std::time::Duration = std::time::Duration::from_secs(2);

    /// The cap row is stored under the canonical address. A bot row keeps
    /// the address as it was typed. Rehydrate matches those by the socket,
    /// not by the exact string.
    fn summon_cap_for_bot(
        caps: &[crate::repos::music_summon_cap::MusicSummonCap],
        server_addr: &str,
    ) -> Option<u32> {
        let row = summon_row_for_bot(caps, server_addr)?;
        let stored = row.cap?;
        match u32::try_from(stored) {
            Ok(n) => Some(n),
            Err(_) => {
                tracing::warn!(
                    server = %row.serverAddr,
                    stored,
                    "stored summon cap is not a u32; this push will not arm summon"
                );
                None
            }
        }
    }

    /// The home channel stored on the same row. `None` when none is
    /// picked; the push then leaves the process without one.
    fn summon_home_for_bot(
        caps: &[crate::repos::music_summon_cap::MusicSummonCap],
        server_addr: &str,
    ) -> Option<u64> {
        let row = summon_row_for_bot(caps, server_addr)?;
        let stored = row.homeChannel?;
        match u64::try_from(stored) {
            Ok(home) if home > 0 => Some(home),
            _ => {
                tracing::warn!(
                    server = %row.serverAddr,
                    stored,
                    "stored summon home is not a channel id; this push carries no home"
                );
                None
            }
        }
    }

    fn summon_row_for_bot<'a>(
        caps: &'a [crate::repos::music_summon_cap::MusicSummonCap],
        server_addr: &str,
    ) -> Option<&'a crate::repos::music_summon_cap::MusicSummonCap> {
        let want = music_bot::canon_server_addr(server_addr);
        if want.is_empty() {
            return None;
        }
        caps.iter()
            .find(|cap| music_bot::canon_server_addr(&cap.serverAddr) == want)
    }

    #[cfg(test)]
    mod tests {
        use super::{summon_cap_for_bot, summon_home_for_bot};
        use crate::repos::music_summon_cap::MusicSummonCap;

        fn row(server_addr: &str, cap: Option<i64>, home: Option<i64>) -> MusicSummonCap {
            MusicSummonCap {
                serverAddr: server_addr.to_string(),
                cap,
                homeChannel: home,
            }
        }

        #[test]
        fn rehydrate_matches_the_canonical_server_address() {
            let caps = vec![row("ts.example:9987", Some(3), None)];
            assert_eq!(summon_cap_for_bot(&caps, "TS.Example:9987"), Some(3));
            assert_eq!(summon_cap_for_bot(&caps, "ts.example"), Some(3));
            assert_eq!(summon_cap_for_bot(&caps, "ts.example:9988"), None);
        }

        #[test]
        fn rehydrate_carries_the_stored_home_and_invents_neither_value() {
            let caps = vec![
                row("ts.example:9987", Some(1), Some(12)),
                row("ts.example:9988", None, Some(30)),
                row("ts.example:9989", Some(2), None),
            ];
            assert_eq!(summon_home_for_bot(&caps, "TS.Example"), Some(12));
            assert_eq!(summon_home_for_bot(&caps, "ts.example:9988"), Some(30));
            assert_eq!(summon_cap_for_bot(&caps, "ts.example:9988"), None);
            assert_eq!(summon_home_for_bot(&caps, "ts.example:9989"), None);
            assert_eq!(summon_home_for_bot(&caps, "other.example"), None);
        }
    }
}

#[cfg(feature = "server")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    server_entry::run().await
}
