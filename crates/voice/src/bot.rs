//! Bot actor — PURA-118 WS-1 / PURA-154 audio integration.
//!
//! One actor task per bot. Owns the `Connection`, drives the lifecycle
//! state machine, dispatches `BotCommand`s, and emits `BotEvent`s onto a
//! broadcast channel.
//!
//! Audio dispatch (PURA-154) is wired through the [`crate::audio`]
//! sibling task: `BotCommand::Audio(Play { source })` spawns an
//! `AudioPipeline` (from `crates/music-bot-audio/`), the sibling task
//! forwards Opus 20 ms frames to this loop over an mpsc, and the
//! connected loop is the only thread that calls `Connection::send_audio`.
//! The borrow-checker dance ("events stream borrows `&mut con` for as
//! long as it lives; build the events future inline as the select arm so
//! it gets dropped each iteration") is the same one the WS-4 prototype
//! settled on — see `crates/ts6-voice-prototype/src/main.rs:152`.
//!
//! Cleanroom rule applies: this file derives the bot loop from the
//! `tsclientlib` upstream API and the existing `ts6-voice-prototype`
//! event-handling pattern only.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};
use tsclientlib::{
    ChannelId as TsChannelId, ClientId, Connection, DisconnectOptions, MessageTarget, Reason,
    StreamItem, events::Event as BookEvent,
};
// `OutCommandExt::send` is the dispatch sink for any `Out…Part` message
// produced by the generated book→messages helpers (`client_move`, etc.).
// The prelude re-exports it as `_` so the methods light up via glob.
use tsclientlib::prelude::*;

use ts6_voice_fixture::{load_or_create_identity, wait_for_connected};

use music_bot_audio::{PipelineEvent, VolumeHandle};

use crate::audio::{self, ActiveAudio, AudioMsg};
use crate::backoff::{ExponentialBackoff, Refusal};
use crate::chat;
use crate::command::{AudioCommand, AudioSource, BotCommand, ChannelId, QueueCommand};
use crate::config::{BotConfig, BotId};
use crate::event::{BotError, BotEvent, DisconnectKind};
use crate::perms::{Caller, PolicyCell};
use crate::state::BotState;
use crate::store::{MusicBotStore, StoreError, Track, TrackId};

/// PURA-347 — frames per playback-progress tick. Opus frames carry 20 ms
/// of audio each, so 50 frames is exactly one second of content. The
/// connected loop emits a `BotEvent::Progress` when the content position
/// (`frames_sent`, including catch-up drops) crosses a multiple of this.
const FRAMES_PER_PROGRESS_TICK: u64 = 50;

/// Run the bot actor to completion. Exits when a `Shutdown` command has
/// been processed and the disconnect has flushed.
///
/// `yt_cookie` is a live-updated cookie-file path (PURA-223). The actor
/// reads the current value each time it starts a new yt-dlp pipeline so
/// a UI-uploaded cookie takes effect on the next track without a restart.
///
/// `bot_volume` is the actor's output gain. A bot the supervisor starts
/// gets its server's shared cell from the director, registered before
/// the actor is spawned, so the server's summon clients play at the same
/// gain. A bot spawned without a director gets a handle of its own.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_bot(
    bot_id: BotId,
    config: BotConfig,
    store: Arc<dyn MusicBotStore>,
    mut rx: mpsc::Receiver<BotCommand>,
    events: broadcast::Sender<BotEvent>,
    yt_cookie: Arc<RwLock<Option<PathBuf>>>,
    yt_api_key: Arc<RwLock<Option<String>>>,
    bot_volume: VolumeHandle,
    policy: PolicyCell,
) {
    let span = tracing::info_span!("music_bot", bot_id = %bot_id, name = %config.name);
    let _enter = span.enter();
    info!("bot actor starting");

    let mut state = BotState::Disconnected;
    let mut backoff = ExponentialBackoff::new(config.backoff);
    // Consecutive handshakes the server refused as a clone or a flood.
    // Those wait longer, with jitter (see `Refusal::delay`). Cleared on a
    // successful connect, like `backoff`.
    let mut refusals: u32 = 0;
    // PURA-351 — the canonical output-gain handle. Owned by the actor so
    // an operator's volume setting survives reconnects (the connected loop
    // is re-entered on each handshake); cloned into every pipeline the bot
    // spawns so a change applies to the live track and every later one.
    //
    // For a supervised bot the handle is the server's shared cell: summon
    // clients on this server play through a clone of it, so the panel
    // slider and `!vol` reach them too. A bot that starts while the
    // server already has a handle takes that one, at its present gain.
    // Re-armed on every successful handshake; consumed by the connected loop.
    let mut connection: Option<Connection> = None;
    let mut shutdown_requested = false;
    // A manual Disconnect must stick. `backoff.reset()` on a successful
    // connect leaves the attempt counter at zero, so the startup
    // auto-connect kick would otherwise send the bot straight back to
    // `Connecting`. Cleared on the next explicit Connect.
    let mut hold_disconnected = false;

    // PURA-396 — pick the connected-loop implementation once, up front. The
    // PURA-389 §2a/2b wire/control split is the default (issue #93); an
    // explicit falsy `VOICE_SPLIT_WIRE_TASK` is the kill switch back to the
    // single loop. The legacy config flag can still force the split on.
    let split_wire = select_split_wire(env_split_wire_task(), config.voice_split_wire_task);
    info!(
        split_wire,
        "PURA-396 — connected-loop mode selected (split wire/control task = {split_wire})",
    );

    if config.auto_connect {
        debug!("auto_connect=true — queuing initial Connect");
    }

    'outer: loop {
        match state {
            BotState::Disconnected => {
                if shutdown_requested {
                    info!("shutdown done — actor exiting");
                    break 'outer;
                }
                let trigger =
                    if config.auto_connect && backoff.attempts() == 0 && !hold_disconnected {
                        Some(BotCommand::Connect)
                    } else {
                        rx.recv().await
                    };
                let Some(cmd) = trigger else {
                    info!("command channel closed — actor exiting");
                    break 'outer;
                };
                match cmd {
                    BotCommand::Connect => {
                        hold_disconnected = false;
                        transition(&mut state, BotState::Connecting, &events);
                    }
                    BotCommand::Shutdown => {
                        shutdown_requested = true;
                        // Disconnected → Disconnecting isn't legal (and
                        // doesn't make sense — there's nothing to tear
                        // down). We loop back, hit the shutdown_requested
                        // gate above, and exit cleanly.
                        continue 'outer;
                    }
                    BotCommand::Disconnect => {
                        debug!("Disconnect ignored — already Disconnected");
                    }
                    BotCommand::Queue(qc) => {
                        // Queue ops are state-agnostic — staging a queue
                        // before connecting is a supported flow (chat
                        // bridge / REST in WS-4 / WS-5 will rely on it).
                        handle_queue_command(bot_id, &store, qc, &events).await;
                    }
                    BotCommand::SetCommandPolicy(p) => set_policy(&policy, p),
                    other => emit_rejected(&events, &other, state),
                }
            }
            BotState::Connecting => {
                // Test-only stand-in for a completed handshake. The real
                // connected loop is not involved: this waiter returns the
                // same `ConnectedExit` a manual Disconnect/Shutdown would,
                // then `apply_connected_exit` runs the production arm.
                #[cfg(test)]
                if consume_scripted_online() {
                    backoff.reset();
                    transition(&mut state, BotState::Connected, &events);
                    let _ = events.send(BotEvent::Connected {
                        client_id: 1,
                        default_channel: 1,
                    });
                    let _ = events.send(BotEvent::JoinedChannel { channel_id: 1 });
                    let outcome = wait_for_scripted_online_command(&mut rx).await;
                    if apply_connected_exit(
                        outcome,
                        None,
                        &mut state,
                        &mut hold_disconnected,
                        &mut shutdown_requested,
                        &mut connection,
                        &events,
                        &mut backoff,
                        &mut rx,
                        bot_id,
                        &store,
                    )
                    .await
                    {
                        break 'outer;
                    }
                    continue 'outer;
                }
                // The handshake itself can sit in `wait_for_connected` for
                // `handshake_timeout`. Read the command channel the whole
                // time so Disconnect / Shutdown are not stuck behind a
                // retry that never succeeds. Queue commands are applied
                // without dropping the in-flight attempt.
                let connect_fut = attempt_connect(&config);
                tokio::pin!(connect_fut);
                let connect_result = loop {
                    tokio::select! {
                        biased;
                        cmd = rx.recv() => {
                            match cmd {
                                None => {
                                    info!("command channel closed — actor exiting");
                                    break 'outer;
                                }
                                // Shutdown and Disconnect drop the in-flight
                                // handshake (`connect_fut`) without sending a
                                // disconnect packet. If the server had already
                                // accepted the client, it may appear as a ghost
                                // until the server times the session out.
                                // Acceptable for now.
                                Some(BotCommand::Shutdown) => {
                                    finish_connect_abort(&mut state, &events, true);
                                    shutdown_requested = true;
                                    continue 'outer;
                                }
                                Some(BotCommand::Disconnect) => {
                                    hold_disconnected = true;
                                    finish_connect_abort(&mut state, &events, false);
                                    continue 'outer;
                                }
                                Some(BotCommand::Connect) => {
                                    debug!("Connect ignored — already Connecting");
                                }
                                Some(BotCommand::Queue(qc)) => {
                                    handle_queue_command(bot_id, &store, qc, &events).await;
                                }
                                Some(BotCommand::SetCommandPolicy(p)) => set_policy(&policy, p),
                                Some(other) => emit_rejected(&events, &other, state),
                            }
                        }
                        result = connect_fut.as_mut() => break result,
                    }
                };
                match connect_result {
                    Ok((con, client_id, default_channel)) => {
                        backoff.reset();
                        refusals = 0;
                        transition(&mut state, BotState::Connected, &events);
                        let _ = events.send(BotEvent::Connected {
                            client_id: client_id.0,
                            default_channel,
                        });
                        let mut current_channel = Some(default_channel);
                        let _ = events.send(BotEvent::JoinedChannel {
                            channel_id: default_channel,
                        });
                        // Drive the connected loop until disconnected.
                        //
                        // PURA-396 — the split path moves `con` into the
                        // spawned wire task and clean-disconnects it there,
                        // so `con_after` comes back `None`; the single-loop
                        // path keeps `con` and disconnects it below.
                        let (outcome, con_after): (ConnectedExit, Option<Connection>) =
                            if split_wire {
                                let outcome = run_split_connected_loop(
                                    con,
                                    &mut state,
                                    &mut current_channel,
                                    &mut rx,
                                    &events,
                                    bot_id,
                                    config.server_addr.as_str(),
                                    &store,
                                    Arc::clone(&yt_cookie),
                                    Arc::clone(&yt_api_key),
                                    bot_volume.clone(),
                                    Arc::clone(&policy),
                                )
                                .await;
                                (outcome, None)
                            } else {
                                let mut con = con;
                                let outcome = run_connected_loop(
                                    &mut con,
                                    &mut state,
                                    &mut current_channel,
                                    &mut rx,
                                    &events,
                                    bot_id,
                                    config.server_addr.as_str(),
                                    &store,
                                    Arc::clone(&yt_cookie),
                                    Arc::clone(&yt_api_key),
                                    bot_volume.clone(),
                                    Arc::clone(&policy),
                                )
                                .await;
                                (outcome, Some(con))
                            };
                        if apply_connected_exit(
                            outcome,
                            con_after,
                            &mut state,
                            &mut hold_disconnected,
                            &mut shutdown_requested,
                            &mut connection,
                            &events,
                            &mut backoff,
                            &mut rx,
                            bot_id,
                            &store,
                        )
                        .await
                        {
                            break 'outer;
                        }
                    }
                    Err(err) => {
                        crate::voice_bug_report::record_handshake_drop(format!("{err:#}"));
                        error!(?err, "handshake failed");
                        let _ =
                            events.send(BotEvent::Error(BotError::Connection(format!("{err:#}"))));
                        let refusal = Refusal::classify(&err);
                        if refusal == Some(Refusal::Flood) {
                            crate::summon::saved_bot_flood_refusal(&config.server_addr);
                        }
                        if let Some(delay) = backoff.next_delay() {
                            let delay = match refusal {
                                Some(kind) => {
                                    refusals = refusals.saturating_add(1);
                                    kind.delay(refusals, delay, crate::backoff::jitter_unit())
                                }
                                None => {
                                    refusals = 0;
                                    delay
                                }
                            };
                            info!(
                                ?delay,
                                ?refusal,
                                attempt = backoff.attempts(),
                                "handshake retry sleep"
                            );
                            match wait_backoff(delay, &mut rx, &events, bot_id, &store, state).await
                            {
                                BackoffWait::Elapsed => {
                                    // Stay in Connecting.
                                    continue 'outer;
                                }
                                BackoffWait::Shutdown => {
                                    finish_connect_abort(&mut state, &events, true);
                                    shutdown_requested = true;
                                }
                                BackoffWait::Disconnect => {
                                    hold_disconnected = true;
                                    finish_connect_abort(&mut state, &events, false);
                                }
                                BackoffWait::Closed => {
                                    info!("command channel closed — actor exiting");
                                    break 'outer;
                                }
                            }
                        } else {
                            error!("max handshake attempts reached — giving up");
                            transition(&mut state, BotState::Disconnected, &events);
                        }
                    }
                }
            }
            BotState::Connected | BotState::InChannel => {
                // Should not be observable here — the connected loop owns
                // these states and only returns after transitioning out.
                // Defensive break to avoid a busy loop if something goes
                // wrong.
                error!(?state, "unexpected state in outer loop — exiting");
                break 'outer;
            }
            BotState::Disconnecting => {
                // Outer loop reaches here only if the connected loop
                // returned without flipping us back to `Disconnected` —
                // shouldn't happen, but bail safely.
                transition(&mut state, BotState::Disconnected, &events);
            }
        }
    }

    if let Some(mut con) = connection.take() {
        clean_disconnect(&mut con, "actor exit").await;
    }
    info!("bot actor exited");
}

/// Apply a connected-loop outcome to the outer state machine.
///
/// Returns `true` when the command channel closed during a reconnect
/// sleep and the actor must exit. The `ConnectedExit::Disconnect` arm
/// sets `hold_disconnected` so a manual disconnect of an already-online
/// bot is not undone by the startup auto-connect kick.
#[allow(clippy::too_many_arguments)]
async fn apply_connected_exit(
    outcome: ConnectedExit,
    mut con_after: Option<Connection>,
    state: &mut BotState,
    hold_disconnected: &mut bool,
    shutdown_requested: &mut bool,
    connection: &mut Option<Connection>,
    events: &broadcast::Sender<BotEvent>,
    backoff: &mut ExponentialBackoff,
    rx: &mut mpsc::Receiver<BotCommand>,
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
) -> bool {
    match outcome {
        ConnectedExit::Shutdown => {
            *shutdown_requested = true;
            // Connected/InChannel → Disconnecting → Disconnected.
            // The state machine rejects skipping Disconnecting; honour
            // both transitions so the public event log is correct.
            transition(state, BotState::Disconnecting, events);
            if let Some(con) = con_after.as_mut() {
                clean_disconnect(con, "shutdown").await;
            }
            transition(state, BotState::Disconnected, events);
            let _ = events.send(BotEvent::Disconnected {
                kind: DisconnectKind::ShutdownRequested,
                reason: "shutdown".into(),
            });
            *connection = None;
        }
        ConnectedExit::Disconnect => {
            // Manual disconnect of a bot that is already online.
            // `backoff.reset()` ran on the successful connect, so without
            // this hold the startup auto-connect fires again immediately.
            *hold_disconnected = true;
            transition(state, BotState::Disconnecting, events);
            if let Some(con) = con_after.as_mut() {
                clean_disconnect(con, "disconnect").await;
            }
            transition(state, BotState::Disconnected, events);
            let _ = events.send(BotEvent::Disconnected {
                kind: DisconnectKind::Clean,
                reason: "disconnect".into(),
            });
            *connection = None;
        }
        ConnectedExit::Dropped(reason) => {
            crate::voice_bug_report::record_handshake_drop(&reason);
            warn!(%reason, "connection dropped — auto-reconnect");
            drop(con_after);
            let _ = events.send(BotEvent::Disconnected {
                kind: DisconnectKind::Dropped,
                reason,
            });
            *connection = None;
            if let Some(delay) = backoff.next_delay() {
                info!(?delay, attempt = backoff.attempts(), "reconnect sleep");
                match wait_backoff(delay, rx, events, bot_id, store, *state).await {
                    BackoffWait::Elapsed => {
                        // Stay in Connecting (legal self-loop).
                        transition(state, BotState::Connecting, events);
                    }
                    BackoffWait::Shutdown => {
                        finish_connect_abort(state, events, true);
                        *shutdown_requested = true;
                    }
                    BackoffWait::Disconnect => {
                        *hold_disconnected = true;
                        finish_connect_abort(state, events, false);
                    }
                    BackoffWait::Closed => {
                        info!("command channel closed — actor exiting");
                        return true;
                    }
                }
            } else {
                error!("max reconnect attempts reached — giving up");
                let _ = events.send(BotEvent::Error(BotError::Internal(
                    "max reconnect attempts reached".into(),
                )));
                // Online → Disconnecting → Disconnected.
                transition(state, BotState::Disconnecting, events);
                transition(state, BotState::Disconnected, events);
            }
        }
    }
    false
}

/// Outcome of the connected-loop. The outer state machine uses this to
/// decide whether to auto-reconnect or finish.
enum ConnectedExit {
    /// Caller asked for a clean disconnect (`Disconnect`).
    Disconnect,
    /// Caller asked for full shutdown (`Shutdown`).
    Shutdown,
    /// Stream errored / ended unexpectedly — auto-reconnect path.
    Dropped(String),
}

/// PURA-358 — a single `run_connected_loop` iteration that runs longer
/// than this starves the audio-drain arm. The audio sibling paces frames
/// on a 20 ms cadence; the `biased` select polls the audio arm first, but
/// once a *non-audio* arm body is executing nothing drains audio until it
/// returns. A body past this threshold means the next frame reaches the
/// wire late — the sporadic mid-song `frame_underrun` (with the frame
/// buffer still full, so consumer-side starvation) reported in PURA-358.
///
/// 10 ms sits below `audio::LATENESS_WARN` (12 ms) so a stalling handler
/// is logged *before* it tips into an audible crackle, yet well above the
/// sub-millisecond cost of normal event/command handling — so it flags a
/// real stall without false-positiving on routine iterations.
const LOOP_STALL_WARN: Duration = Duration::from_millis(10);

/// PURA-358 — emit a `connected_loop_stall` WARN when a select-arm body
/// outran [`LOOP_STALL_WARN`]. `detail` is only formatted when the stall
/// actually fired, so the hot path pays nothing on a healthy iteration.
fn note_first_wire_frame(started_at: std::time::Instant, events: &broadcast::Sender<BotEvent>) {
    let elapsed_ms = started_at.elapsed().as_millis() as u64;
    crate::voice_bug_report::record_first_frame_on_wire(elapsed_ms);
    info!(
        target: "music_bot_latency",
        stage = "first_frame_on_wire",
        elapsed_ms,
        "first Opus frame sent on the wire — playback audible",
    );
    // THE-927 — clear any dashboard "Resolving YouTube…" pill the
    // chat command lit up.
    let _ = events.send(BotEvent::FirstFrameOnWire);
}

fn note_content_progress(
    events: &broadcast::Sender<BotEvent>,
    seek_base_secs: u64,
    before: u64,
    after: u64,
) {
    let before_tick = before / FRAMES_PER_PROGRESS_TICK;
    let after_tick = after / FRAMES_PER_PROGRESS_TICK;
    if after_tick > before_tick {
        let _ = events.send(BotEvent::Progress {
            elapsed_secs: seek_base_secs + after_tick,
        });
    }
}

fn log_loop_stall(arm: &'static str, arm_start: Instant, detail: impl FnOnce() -> String) {
    let elapsed = arm_start.elapsed();
    if elapsed >= LOOP_STALL_WARN {
        emit_loop_stall(arm, elapsed, detail());
    }
}

/// Audio-arm stall line. A fully dropped catch-up tick logs
/// `audio_msg=catchup_dropped dropped={n}` even when the arm finished
/// under [`LOOP_STALL_WARN`]. Every other tick keeps that 10 ms gate.
/// Still one line per tick — the same shape as [`log_loop_stall`], not a
/// per-frame line.
fn log_audio_arm_stall(
    arm: &'static str,
    arm_start: Instant,
    kind: &str,
    wire_sent: u64,
    dropped: u64,
) {
    let elapsed = arm_start.elapsed();
    if let Some(detail) =
        audio::audio_arm_stall_detail(kind, wire_sent, dropped, elapsed, LOOP_STALL_WARN)
    {
        emit_loop_stall(arm, elapsed, detail);
    }
}

fn emit_loop_stall(arm: &'static str, elapsed: Duration, detail: String) {
    let elapsed_ms = elapsed.as_millis() as u64;
    crate::voice_bug_report::record_connected_loop_stall(arm, elapsed_ms, &detail);
    warn!(
        target: "music_bot_latency",
        stage = "connected_loop_stall",
        arm,
        detail = %detail,
        elapsed_ms,
        "connected-loop arm body outran the 20 ms audio-frame cadence — the \
         audio-drain arm was starved this long; correlate with a mid-song \
         frame_underrun (buffered_frames full) to confirm it reached the wire",
    );
}

/// `BotCommand::SetCommandPolicy` that reached the actor. `BotHandle`
/// normally applies it before it gets here; a command sent on the raw
/// channel still lands in the same cell instead of being rejected.
fn set_policy(cell: &PolicyCell, policy: crate::ChatCommandPolicy) {
    *cell.write().unwrap_or_else(|err| err.into_inner()) = policy;
}

/// Stable `&'static str` name for a [`BotCommand`] — used by
/// rejected-command logging and the connected-loop stall watchdog.
fn command_label(cmd: &BotCommand) -> &'static str {
    match cmd {
        BotCommand::Connect => "Connect",
        BotCommand::Disconnect => "Disconnect",
        BotCommand::JoinChannel(_) => "JoinChannel",
        BotCommand::LeaveChannel => "LeaveChannel",
        BotCommand::Shutdown => "Shutdown",
        BotCommand::Audio(_) => "Audio",
        BotCommand::Queue(_) => "Queue",
        BotCommand::SetCommandPolicy(_) => "SetCommandPolicy",
    }
}

/// PURA-358 — stable `&'static str` name for a [`StreamItem`] variant, so
/// the connected-loop stall watchdog can attribute a slow event-arm
/// iteration to the kind of protocol event that held the loop.
fn stream_item_label(item: &StreamItem) -> &'static str {
    match item {
        StreamItem::BookEvents(_) => "BookEvents",
        StreamItem::DisconnectedTemporarily(_) => "DisconnectedTemporarily",
        StreamItem::IdentityLevelIncreasing(_) => "IdentityLevelIncreasing",
        StreamItem::IdentityLevelIncreased => "IdentityLevelIncreased",
        _ => "other",
    }
}

/// Drive the event stream + command queue while the bot is online.
/// Mirrors `ts6-voice-prototype`'s borrow-checker dance: build the events
/// future inline as the select arm so it gets dropped at each iteration,
/// freeing `&mut con` for command dispatch / `send_audio` in the body.
#[allow(clippy::too_many_arguments)]
async fn run_connected_loop(
    con: &mut Connection,
    state: &mut BotState,
    current_channel: &mut Option<ChannelId>,
    rx: &mut mpsc::Receiver<BotCommand>,
    events: &broadcast::Sender<BotEvent>,
    bot_id: BotId,
    server: &str,
    store: &Arc<dyn MusicBotStore>,
    yt_cookie: Arc<RwLock<Option<PathBuf>>>,
    yt_api_key: Arc<RwLock<Option<String>>>,
    bot_volume: VolumeHandle,
    policy: PolicyCell,
) -> ConnectedExit {
    // PURA-154 — `current_audio` is `Some` while a pipeline is spawned.
    // The connected loop is the sole owner: the actor's lifecycle owns
    // teardown (drop on shutdown / drop on reconnect), and Stop / Play
    // commands flip it in place.
    let mut current_audio: Option<ActiveAudio> = None;

    loop {
        tokio::select! {
            biased;
            // PURA-342 — audio frames first. The sibling paces frames at a
            // 20 ms cadence, so this arm becomes ready at most once per 20 ms;
            // the gap between frames still belongs to the event stream below.
            // But when a frame *is* due it must reach the wire before the next
            // protocol event is processed. The connect/book-sync handshake
            // streams a burst of TS6 events — exactly the startup window —
            // and with the event arm first that burst monopolised the loop:
            // audio frames piled in `audio_rx`, the sibling blocked on its
            // send, and the wire gapped (audible startup crackle, PURA-342).
            // The frame buffer is not underrunning when this happens — it
            // stays full; the connected loop simply wasn't polling this arm.
            audio_msg = async {
                // Unwrap is sound because the guard below gates entry;
                // `audio_rx` is `Some` for the whole life of `current_audio`
                // on this single-loop path (only the split path `take`s it).
                current_audio.as_mut().unwrap().audio_rx.as_mut().unwrap().recv().await
            }, if current_audio.is_some() => {
                // PURA-358 — time the audio-arm body. `send_audio`
                // contention on a `frame`, or an ~11 s yt-dlp auto-advance
                // on a `finished`, both stall the loop here.
                let arm_start = Instant::now();
                let (kind, wire_sent, dropped) = if let Some(msg) = audio_msg {
                    let batch = {
                        let rx = current_audio.as_mut().unwrap().audio_rx.as_mut().unwrap();
                        audio::catchup_batch(msg, rx)
                    };
                    drive_catchup_batch(
                        batch,
                        con,
                        &mut current_audio,
                        bot_id,
                        store,
                        events,
                        &yt_cookie,
                        &bot_volume,
                    )
                    .await
                } else {
                    // Sibling closed. Same path as before the catch-up gate.
                    let kind = handle_audio_msg(
                        &mut WireSink::Direct(&mut *con),
                        None,
                        &mut current_audio,
                        bot_id,
                        store,
                        events,
                        &yt_cookie,
                        &bot_volume,
                    )
                    .await;
                    (kind, 0, 0)
                };
                log_audio_arm_stall("audio", arm_start, kind, wire_sent, dropped);
            },
            ev = async { con.events().next().await } => match ev {
                Some(Ok(item)) => {
                    // PURA-358 — time the event-arm body. A heavy TS6
                    // event handler, or a chat command that runs a
                    // synchronous network round-trip, stalls the loop here.
                    let arm_start = Instant::now();
                    let item_label = stream_item_label(&item);
                    // PURA-122 WS-4 — pull any in-channel chat messages
                    // out of `BookEvents` BEFORE the channel-update logic
                    // consumes the item. Cheap because we only clone the
                    // event vector when chat is actually present.
                    let chat_msgs = extract_channel_chat(&item, con);
                    let chat_lines = chat_msgs.len();
                    if let Some(channel) = handle_stream_item(item, con)
                        && Some(channel) != *current_channel {
                            *current_channel = Some(channel);
                            transition(state, BotState::InChannel, events);
                            let _ = events.send(BotEvent::JoinedChannel { channel_id: channel });
                        }
                    for msg in chat_msgs {
                        // PURA-340 — `current_audio` + `yt_cookie` are
                        // threaded in so a queue-mutating chat command
                        // (`!play` etc.) can actually start the pipeline.
                        dispatch_chat_line(
                            &mut WireSink::Direct(&mut *con),
                            &mut current_audio,
                            bot_id,
                            server,
                            store,
                            events,
                            &yt_cookie,
                            &yt_api_key,
                            &bot_volume,
                            &policy,
                            &msg,
                        )
                        .await;
                    }
                    log_loop_stall("event", arm_start, || {
                        format!("item={item_label} chat_lines={chat_lines}")
                    });
                }
                Some(Err(err)) => {
                    return ConnectedExit::Dropped(format!("stream error: {err}"));
                }
                None => return ConnectedExit::Dropped("stream ended".into()),
            },
            cmd = rx.recv() => match cmd {
                Some(BotCommand::Disconnect) => {
                    if audio::tear_down(&mut current_audio) {
                        audio::send_voice_stop(con);
                        audio::inline_flush(con);
                        let _ = events.send(BotEvent::AudioFinished {
                            reason: "disconnect".into(),
                        });
                    }
                    return ConnectedExit::Disconnect;
                }
                Some(BotCommand::Shutdown) => {
                    if audio::tear_down(&mut current_audio) {
                        audio::send_voice_stop(con);
                        audio::inline_flush(con);
                        let _ = events.send(BotEvent::AudioFinished {
                            reason: "shutdown".into(),
                        });
                    }
                    return ConnectedExit::Shutdown;
                }
                Some(BotCommand::Connect) => {
                    debug!("Connect ignored — already online");
                }
                Some(BotCommand::JoinChannel(target)) => {
                    if let Err(err) = send_channel_move(con, target) {
                        let _ = events.send(BotEvent::Error(BotError::Connection(format!("{err:#}"))));
                    }
                    // The `JoinedChannel` event fires when the book event
                    // confirms the move — see handle_stream_item.
                }
                Some(BotCommand::LeaveChannel) => {
                    // Returning to the server's default channel = move
                    // back to channel id 0 (the server places us in
                    // `default_channel` per options). For WS-1 this is a
                    // best-effort no-op pending WS-3 channel hierarchy
                    // tracking; the event still fires for symmetry so
                    // callers can wire UI off it.
                    let _ = events.send(BotEvent::LeftChannel);
                    if let Some(id) = *current_channel {
                        debug!(channel_id = id, "LeaveChannel — staying in current channel until WS-3 default-channel tracking lands");
                    }
                }
                Some(BotCommand::Audio(audio_cmd)) => {
                    // PURA-358 — `AudioCommand::Play` / `Seek` resolve via
                    // yt-dlp (~11 s) inline on this loop; time the body so a
                    // command-driven stall is attributed, not just guessed.
                    let arm_start = Instant::now();
                    handle_audio_command(
                        &mut WireSink::Direct(&mut *con),
                        audio_cmd,
                        &mut current_audio,
                        bot_id,
                        store,
                        events,
                        &yt_cookie,
                        &bot_volume,
                    ).await;
                    log_loop_stall("command", arm_start, || "cmd=Audio".to_string());
                }
                Some(BotCommand::Queue(qc)) => {
                    // PURA-358 — queue mutations hit the store (DB round
                    // trips); time the body so a slow store call is logged.
                    let arm_start = Instant::now();
                    handle_queue_command(bot_id, store, qc, events).await;
                    log_loop_stall("command", arm_start, || "cmd=Queue".to_string());
                }
                Some(BotCommand::SetCommandPolicy(p)) => set_policy(&policy, p),
                None => return ConnectedExit::Dropped("command channel closed".into()),
            },
        }
    }
}

// ===========================================================================
// PURA-396 / PURA-389 §2a+2b — split wire/control connected loop.
//
// The single-loop `run_connected_loop` above polls audio, protocol events,
// and commands from one `select!`. PURA-389a measured that ~79 % of the
// residual `arm=audio` stall is candidate C — a paced frame waiting in the
// sibling→loop mpsc behind a busy event/command arm (book bursts, chat
// dispatch, an ~11 s yt-dlp resolve). The fix is to give the connection a
// dedicated **wire task** whose every loop iteration is structurally bounded
// to one frame / one event / one command, and move all the heavy work to a
// **control task**. `tsclientlib::Connection` is single-owner, so the wire
// task owns it outright and the control task reaches the wire only through
// the `WireCmd` channel.
//
// On by default since issue #93 (it has run on the Contabo host since
// PURA-396). `VOICE_SPLIT_WIRE_TASK=0` selects the single-loop path above,
// which stays as the rollback.
// ===========================================================================

/// Issue #93 — the split wire/control loop is the default connected loop.
const DEFAULT_SPLIT_WIRE_TASK: bool = true;

/// Issue #93 — the connected-loop choice. An explicit env override wins;
/// otherwise the split loop, which the legacy config flag can only force on.
fn select_split_wire(env: Option<bool>, config_flag: bool) -> bool {
    env.unwrap_or(DEFAULT_SPLIT_WIRE_TASK || config_flag)
}

/// PURA-396 — the `VOICE_SPLIT_WIRE_TASK` override, if set. `None` (unset or
/// unrecognised) means [`DEFAULT_SPLIT_WIRE_TASK`].
fn env_split_wire_task() -> Option<bool> {
    split_flag_override(std::env::var("VOICE_SPLIT_WIRE_TASK").ok().as_deref())
}

/// PURA-396 — parse the env override: trimmed, case-insensitive on the
/// common spellings. Pure so it is unit-testable without touching the
/// process environment.
fn split_flag_override(value: Option<&str>) -> Option<bool> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "yes" | "on") => Some(true),
        Some("0" | "false" | "no" | "off") => Some(false),
        _ => None,
    }
}

/// PURA-396 — a command for the wire task: an operation that needs
/// `&mut Connection`. The control task produces these; the wire task is the
/// sole executor. A single FIFO `mpsc` keeps audio vs. voice-stop ordering:
/// `ClearAudio`/`VoiceStop` issued on teardown are dequeued in send order.
enum WireCmd {
    /// Install a freshly-spawned pipeline's frame receiver. `epoch` tags the
    /// pipeline generation so a stale teardown event from a since-replaced
    /// pipeline can be discarded by the control task.
    InstallAudio {
        rx: mpsc::Receiver<AudioMsg>,
        started_at: std::time::Instant,
        seek_base_secs: u64,
        epoch: u64,
    },
    /// Drop the installed frame receiver — discards any frames still buffered
    /// behind it (teardown with no replacement, e.g. `!stop`).
    ClearAudio,
    /// Empty-payload voice packet — flushes listener jitter buffers.
    VoiceStop,
    /// `clientmove` to a channel.
    ChannelMove(ChannelId),
    /// A channel-chat reply line.
    ChatReply(String),
    /// Clean-disconnect the connection and exit the wire task.
    Disconnect { shutdown: bool },
}

/// PURA-396 — an event from the wire task back to the control task. The
/// audio-lifecycle variants carry the pipeline-generation `epoch` so the
/// control task can ignore an event from a pipeline it has already replaced.
enum WireEvent {
    /// Own client's channel per the latest book update.
    Channel(ChannelId),
    /// Channel-chat lines extracted from a `BookEvents` item.
    Chat(Vec<ChatLine>),
    /// A pipeline out-of-band event (ICY metadata, warning, EOS).
    Pipeline(PipelineEvent),
    /// The sibling drained cleanly and sent `Finished`. `frames_sent` is
    /// the content position (wire frames plus drops). `wire_frames` is
    /// how many of those actually went out; the control task's 0-frame
    /// check uses that, because the control side does not count.
    AudioFinished {
        frames_sent: u64,
        wire_frames: u64,
        epoch: u64,
    },
    /// The sibling channel closed without a `Finished` (crash path).
    SiblingClosed { epoch: u64 },
    /// `send_audio` returned an error for a frame.
    SendFailed { error: String, epoch: u64 },
    /// The connection event stream errored or ended.
    Dropped(String),
}

/// PURA-396 — the sink for the handful of operations that need
/// `&mut Connection`. The single-loop path wraps the connection directly; the
/// split path forwards a [`WireCmd`] to the wire task. One `WireSink` lets
/// `handle_audio_msg` / `handle_audio_command` / `dispatch_chat_line` /
/// `apply_chat_audio_action` serve both paths unchanged.
enum WireSink<'a> {
    Direct(&'a mut Connection),
    Split(&'a mpsc::UnboundedSender<WireCmd>),
}

impl WireSink<'_> {
    /// Send an empty-payload voice packet (jitter-buffer flush).
    fn voice_stop(&mut self) {
        match self {
            WireSink::Direct(con) => audio::send_voice_stop(*con),
            WireSink::Split(tx) => {
                let _ = tx.send(WireCmd::VoiceStop);
            }
        }
    }

    /// [`Self::voice_stop`] plus, on the single-loop path, an inline flush
    /// of the packet just enqueued. No-op flush when `VOICE_INLINE_FLUSH`
    /// is off. The split path flushes inside the wire task, which is the
    /// task that actually calls `send_audio`.
    fn voice_stop_and_flush(&mut self) {
        self.voice_stop();
        if let WireSink::Direct(con) = self {
            audio::inline_flush(*con);
        }
    }

    /// Drop the wire task's installed frame receiver. No-op on the
    /// single-loop path — there the receiver lives inside `ActiveAudio` and
    /// is already gone with the `audio::tear_down` the caller just ran.
    fn clear_audio(&mut self) {
        if let WireSink::Split(tx) = self {
            let _ = tx.send(WireCmd::ClearAudio);
        }
    }

    /// `clientmove` to `target`.
    fn channel_move(&mut self, target: ChannelId) -> Result<()> {
        match self {
            WireSink::Direct(con) => send_channel_move(con, target),
            WireSink::Split(tx) => {
                let _ = tx.send(WireCmd::ChannelMove(target));
                Ok(())
            }
        }
    }

    /// Send a channel-chat reply line.
    fn chat_reply(&mut self, line: String) {
        match self {
            WireSink::Direct(con) => chat::send_reply(con, &line),
            WireSink::Split(tx) => {
                let _ = tx.send(WireCmd::ChatReply(line));
            }
        }
    }

    /// Send one paced Opus frame. Only the single-loop path reaches this — in
    /// the split path the wire task owns frame sends, so the control task
    /// never routes an `AudioMsg::Frame` through `handle_audio_msg`.
    #[allow(clippy::result_large_err)]
    fn send_opus_frame(
        &mut self,
        opus: &[u8],
        enqueued_at: std::time::Instant,
        monitor: &mut audio::SendTimingMonitor,
    ) -> Result<(), tsclientlib::Error> {
        match self {
            // Single-loop path keeps `block_in_place` (rollback fidelity).
            WireSink::Direct(con) => audio::send_opus_frame(*con, opus, enqueued_at, monitor, true),
            WireSink::Split(_) => {
                unreachable!("split path: the wire task owns frame sends")
            }
        }
    }
}

/// PURA-396 — per-play frame-side state owned by the wire task. The
/// control-side counterpart stays in `ActiveAudio`.
struct WirePlay {
    /// Paced Opus frames + pipeline events from the audio sibling.
    rx: mpsc::Receiver<AudioMsg>,
    /// Content position and the first-audible milestone.
    clock: audio::ContentClock,
    /// Pipeline-spawn instant — `first_frame_on_wire` latency anchor.
    started_at: std::time::Instant,
    /// Playback offset this pipeline (re)started at (PURA-352 seek).
    seek_base_secs: u64,
    /// A/B/C send-path attribution accumulator (PURA-389a), per play.
    send_monitor: audio::SendTimingMonitor,
    /// Pipeline generation — echoed on the lifecycle `WireEvent`s.
    epoch: u64,
}

/// One message handled by the wire task.
struct ConsumedAudio {
    /// Stop walking a coalesced batch (a `send_audio` error tore the
    /// play down; a trailing `Finished` from that batch must not also run).
    stop: bool,
    kind: &'static str,
    /// 1 when this message was an Opus frame handed to `send_audio`.
    wire_sent: u64,
}

/// Handle one message on the wire task.
async fn consume_wire_audio_msg(
    msg: AudioMsg,
    play: &mut Option<WirePlay>,
    con: &mut impl audio::OutgoingVoice,
    wire_evt_tx: &mpsc::UnboundedSender<WireEvent>,
    events: &broadcast::Sender<BotEvent>,
) -> ConsumedAudio {
    match msg {
        AudioMsg::Frame {
            bytes, enqueued_at, ..
        } => {
            let Some(p) = play.as_mut() else {
                return ConsumedAudio {
                    stop: true,
                    kind: "frame",
                    wire_sent: 0,
                };
            };
            let started_at = p.started_at;
            let seek_base = p.seek_base_secs;
            let before = p.clock.frames_sent;
            let tick = audio::account_send_tick(&mut p.clock, &mut p.send_monitor, 1, 0);
            if tick.first_audible {
                note_first_wire_frame(started_at, events);
            }
            note_content_progress(events, seek_base, before, tick.position);
            // PURA-396 2b — `false`: no `block_in_place`. The
            // wire task does nothing but wire I/O, so wrapping
            // the microsecond send buys only churn (candidate A).
            if let Err(err) =
                audio::send_opus_frame(con, &bytes, enqueued_at, &mut p.send_monitor, false)
            {
                crate::voice_bug_report::record_send_audio_error(&err);
                error!(?err, "send_audio failed on the wire task");
                let epoch = p.epoch;
                *play = None;
                let _ = wire_evt_tx.send(WireEvent::SendFailed {
                    error: err.to_string(),
                    epoch,
                });
                return ConsumedAudio {
                    stop: true,
                    kind: "frame",
                    wire_sent: 1,
                };
            }
            // Same wake-up as the enqueue. No-op unless VOICE_INLINE_FLUSH.
            audio::inline_flush(con);
            ConsumedAudio {
                stop: false,
                kind: "frame",
                wire_sent: 1,
            }
        }
        AudioMsg::PipelineEvent(ev) => {
            let _ = wire_evt_tx.send(WireEvent::Pipeline(ev));
            ConsumedAudio {
                stop: false,
                kind: "pipeline",
                wire_sent: 0,
            }
        }
        AudioMsg::CatchupDropped(n) => {
            audio::note_catchup_drops(n);
            if let Some(p) = play.as_mut() {
                let seek_base = p.seek_base_secs;
                let before = p.clock.frames_sent;
                let tick =
                    audio::account_send_tick(&mut p.clock, &mut p.send_monitor, 0, u64::from(n));
                note_content_progress(events, seek_base, before, tick.position);
            }
            ConsumedAudio {
                stop: false,
                kind: "catchup_dropped",
                wire_sent: 0,
            }
        }
        AudioMsg::Finished => {
            let p = play.take().expect("guard ensures Some");
            let _ = wire_evt_tx.send(WireEvent::AudioFinished {
                frames_sent: p.clock.frames_sent,
                wire_frames: p.clock.wire_frames,
                epoch: p.epoch,
            });
            ConsumedAudio {
                stop: false,
                kind: "finished",
                wire_sent: 0,
            }
        }
    }
}

/// Operations the wire send loop uses besides [`audio::OutgoingVoice`].
/// [`Connection`] forwards to the real client. The loop test supplies a
/// scripted stand-in so it can watch flush versus the next `events()` poll
/// without a TeamSpeak server. Not a public hook.
trait VoiceLoopConn: audio::OutgoingVoice {
    async fn next_event(&mut self) -> Option<std::result::Result<StreamItem, tsclientlib::Error>>;

    fn channel_move(&mut self, target: ChannelId) -> Result<()>;

    fn chat_reply(&mut self, line: &str);

    async fn shutdown(&mut self, reason: &str);

    fn extract_chat(&self, item: &StreamItem) -> Vec<ChatLine>;

    fn handle_item(&mut self, item: StreamItem) -> Option<ChannelId>;
}

impl VoiceLoopConn for Connection {
    async fn next_event(&mut self) -> Option<std::result::Result<StreamItem, tsclientlib::Error>> {
        self.events().next().await
    }

    fn channel_move(&mut self, target: ChannelId) -> Result<()> {
        send_channel_move(self, target)
    }

    fn chat_reply(&mut self, line: &str) {
        chat::send_reply(self, line);
    }

    async fn shutdown(&mut self, reason: &str) {
        clean_disconnect(self, reason).await
    }

    fn extract_chat(&self, item: &StreamItem) -> Vec<ChatLine> {
        extract_channel_chat(item, self)
    }

    fn handle_item(&mut self, item: StreamItem) -> Option<ChannelId> {
        handle_stream_item(item, self)
    }
}

/// PURA-396 §2a — the **wire task**. Sole owner of `&mut Connection`. Its
/// `select!` has exactly three arms — a paced frame, a protocol event, a wire
/// command — and every arm body is bounded to one cheap operation, so the
/// 20 ms audio cadence is structurally isolated from the control task's chat
/// / queue / yt-dlp work. Consumes the `Connection`; clean-disconnects it on
/// a `WireCmd::Disconnect`.
async fn run_wire_task(
    con: Connection,
    wire_cmd_rx: mpsc::UnboundedReceiver<WireCmd>,
    wire_evt_tx: mpsc::UnboundedSender<WireEvent>,
    events: broadcast::Sender<BotEvent>,
) {
    run_wire_loop(con, wire_cmd_rx, wire_evt_tx, events).await
}

async fn run_wire_loop<C: VoiceLoopConn>(
    mut con: C,
    mut wire_cmd_rx: mpsc::UnboundedReceiver<WireCmd>,
    wire_evt_tx: mpsc::UnboundedSender<WireEvent>,
    events: broadcast::Sender<BotEvent>,
) {
    let mut play: Option<WirePlay> = None;

    loop {
        tokio::select! {
            biased;
            // Paced audio frames first — the 20 ms cadence must win the race.
            msg = async { play.as_mut().unwrap().rx.recv().await }, if play.is_some() => {
                let arm_start = Instant::now();
                match msg {
                    Some(msg) => {
                        // VOICE_INLINE_FLUSH (default off) drops each
                        // frame whose slot is more than N periods old.
                        // Off: `catchup_batch` is the single message and
                        // does not read ahead.
                        let batch = {
                            let rx = &mut play.as_mut().unwrap().rx;
                            audio::catchup_batch(msg, rx)
                        };
                        let dropped = batch.dropped as u64;
                        let mut stop = false;
                        let mut kind = "frame";
                        let mut wire_sent = 0u64;
                        match batch.messages {
                            audio::CatchupMessages::Single(one) => {
                                // One message: nothing follows it in this batch,
                                // so the stop flag has no further work to skip.
                                let consumed = consume_wire_audio_msg(
                                    one,
                                    &mut play,
                                    &mut con,
                                    &wire_evt_tx,
                                    &events,
                                )
                                .await;
                                kind = consumed.kind;
                                wire_sent = consumed.wire_sent;
                            }
                            audio::CatchupMessages::Multi(many) => {
                                for one in many {
                                    if stop {
                                        break;
                                    }
                                    let consumed = consume_wire_audio_msg(
                                        one,
                                        &mut play,
                                        &mut con,
                                        &wire_evt_tx,
                                        &events,
                                    )
                                    .await;
                                    kind = consumed.kind;
                                    wire_sent += consumed.wire_sent;
                                    stop = consumed.stop;
                                }
                            }
                        }
                        // `batch.dropped` is the cap's count for this tick.
                        // A `CatchupDropped` still in the messages was
                        // applied inside `consume_wire_audio_msg` and is
                        // not also in `dropped`. Drops count before the
                        // first wire frame.
                        if dropped > 0
                            && let Some(p) = play.as_mut()
                        {
                            let seek_base = p.seek_base_secs;
                            let before = p.clock.frames_sent;
                            let tick = audio::account_send_tick(
                                &mut p.clock,
                                &mut p.send_monitor,
                                0,
                                dropped,
                            );
                            note_content_progress(&events, seek_base, before, tick.position);
                        }
                        if audio::inline_flush_is_enabled() {
                            audio::maybe_log_inline_flush();
                        }
                        log_audio_arm_stall("wire_audio", arm_start, kind, wire_sent, dropped);
                    }
                    None => {
                        // Sibling channel closed without a `Finished`.
                        let epoch = play.take().expect("guard ensures Some").epoch;
                        let _ = wire_evt_tx.send(WireEvent::SiblingClosed { epoch });
                        // Should never trip — the body is one channel push.
                        log_loop_stall("wire_audio", arm_start, || "frame".to_string());
                    }
                }
            },
            cmd = wire_cmd_rx.recv() => match cmd {
                Some(WireCmd::InstallAudio { rx, started_at, seek_base_secs, epoch }) => {
                    // A fresh play builds a new send-ahead pacer and bursts
                    // another lead. If a receiver is still installed, the
                    // listener's jitter buffer still holds the previous one.
                    // The end-of-voice packet resets that buffer, the same
                    // way Stop / SkipNext / Seek do. Lead 0 has no pacer
                    // and no burst; this packet is the reset, not a lead.
                    if play.is_some() {
                        audio::send_voice_stop(&mut con);
                        audio::inline_flush(&mut con);
                    }
                    play = Some(WirePlay {
                        rx,
                        clock: audio::ContentClock::default(),
                        started_at,
                        seek_base_secs,
                        send_monitor: audio::SendTimingMonitor::new(),
                        epoch,
                    });
                }
                Some(WireCmd::ClearAudio) => {
                    play = None;
                }
                Some(WireCmd::VoiceStop) => {
                    audio::send_voice_stop(&mut con);
                    audio::inline_flush(&mut con);
                }
                Some(WireCmd::ChannelMove(target)) => {
                    if let Err(err) = con.channel_move(target) {
                        let _ = events.send(BotEvent::Error(BotError::Connection(format!(
                            "{err:#}"
                        ))));
                    }
                }
                Some(WireCmd::ChatReply(line)) => con.chat_reply(&line),
                Some(WireCmd::Disconnect { shutdown }) => {
                    con.shutdown(if shutdown { "shutdown" } else { "disconnect" })
                        .await;
                    return;
                }
                None => {
                    // Control task gone — exit without a clean disconnect
                    // (the actor is already tearing down).
                    return;
                }
            },
            ev = async { con.next_event().await } => {
                let arm_start = Instant::now();
                match ev {
                    Some(Ok(item)) => {
                        let item_label = stream_item_label(&item);
                        // Extract chat (borrows `&item`) before the
                        // channel-update logic consumes the item.
                        let chat_msgs = con.extract_chat(&item);
                        let chat_lines = chat_msgs.len();
                        if !chat_msgs.is_empty() {
                            let _ = wire_evt_tx.send(WireEvent::Chat(chat_msgs));
                        }
                        if let Some(channel) = con.handle_item(item) {
                            let _ = wire_evt_tx.send(WireEvent::Channel(channel));
                        }
                        log_loop_stall("wire_event", arm_start, || {
                            format!("item={item_label} chat_lines={chat_lines}")
                        });
                    }
                    Some(Err(err)) => {
                        let _ = wire_evt_tx.send(WireEvent::Dropped(format!("stream error: {err}")));
                        return;
                    }
                    None => {
                        let _ = wire_evt_tx.send(WireEvent::Dropped("stream ended".into()));
                        return;
                    }
                }
            },
        }
    }
}

/// PURA-396 — hand any freshly-spawned pipeline's frame receiver to the wire
/// task. Centralised at the top of the control loop so every spawn site
/// (direct `Play`, chat `!play`, queue auto-advance, seek) is covered by one
/// call. Bumps the pipeline-generation `epoch` so a later teardown event from
/// this generation is attributable.
fn install_pending_audio(
    current_audio: &mut Option<ActiveAudio>,
    epoch: &mut u64,
    wire_cmd_tx: &mpsc::UnboundedSender<WireCmd>,
) {
    let Some(active) = current_audio.as_mut() else {
        return;
    };
    let Some(rx) = active.audio_rx.take() else {
        return;
    };
    *epoch += 1;
    let _ = wire_cmd_tx.send(WireCmd::InstallAudio {
        rx,
        started_at: active.started_at,
        seek_base_secs: active.seek_base_secs,
        epoch: *epoch,
    });
}

/// PURA-396 §2a — the **control loop**. Spawns the [`run_wire_task`] and then
/// runs in place doing all the heavy work: chat dispatch, queue DB, pipeline
/// lifecycle, `BotEvent` broadcast. It no longer holds `&mut Connection`, so
/// it may stall freely — an ~11 s yt-dlp resolve here never gaps the wire,
/// because paced frames flow sibling → wire task directly and never traverse
/// this loop (the candidate-C fix).
///
/// Consumes `con` (moved into the wire task). Returns the same
/// [`ConnectedExit`] contract as `run_connected_loop`; the clean disconnect
/// happens inside the wire task on the caller-driven exits.
#[allow(clippy::too_many_arguments)]
async fn run_split_connected_loop(
    con: Connection,
    state: &mut BotState,
    current_channel: &mut Option<ChannelId>,
    rx: &mut mpsc::Receiver<BotCommand>,
    events: &broadcast::Sender<BotEvent>,
    bot_id: BotId,
    server: &str,
    store: &Arc<dyn MusicBotStore>,
    yt_cookie: Arc<RwLock<Option<PathBuf>>>,
    yt_api_key: Arc<RwLock<Option<String>>>,
    bot_volume: VolumeHandle,
    policy: PolicyCell,
) -> ConnectedExit {
    let (wire_cmd_tx, wire_cmd_rx) = mpsc::unbounded_channel::<WireCmd>();
    let (wire_evt_tx, mut wire_evt_rx) = mpsc::unbounded_channel::<WireEvent>();
    let wire_handle = tokio::spawn(run_wire_task(con, wire_cmd_rx, wire_evt_tx, events.clone()));

    // Control-side audio state. `current_audio` is the pipeline lifecycle
    // handle (pause / seek / teardown); the frame-side counterpart lives in
    // the wire task's `WirePlay`. `audio_epoch` is the current pipeline
    // generation — see `install_pending_audio`.
    let mut current_audio: Option<ActiveAudio> = None;
    let mut audio_epoch: u64 = 0;

    let exit = loop {
        // Install any pipeline the previous iteration spawned.
        install_pending_audio(&mut current_audio, &mut audio_epoch, &wire_cmd_tx);

        tokio::select! {
            wevt = wire_evt_rx.recv() => match wevt {
                Some(WireEvent::Channel(channel)) => {
                    if Some(channel) != *current_channel {
                        *current_channel = Some(channel);
                        transition(state, BotState::InChannel, events);
                        let _ = events.send(BotEvent::JoinedChannel { channel_id: channel });
                    }
                }
                Some(WireEvent::Chat(lines)) => {
                    for msg in lines {
                        dispatch_chat_line(
                            &mut WireSink::Split(&wire_cmd_tx),
                            &mut current_audio,
                            bot_id,
                            server,
                            store,
                            events,
                            &yt_cookie,
                            &yt_api_key,
                            &bot_volume,
                            &policy,
                            &msg,
                        )
                        .await;
                    }
                }
                Some(WireEvent::Pipeline(ev)) => {
                    handle_audio_msg(
                        &mut WireSink::Split(&wire_cmd_tx),
                        Some(AudioMsg::PipelineEvent(ev)),
                        &mut current_audio,
                        bot_id,
                        store,
                        events,
                        &yt_cookie,
                        &bot_volume,
                    )
                    .await;
                }
                Some(WireEvent::AudioFinished {
                    frames_sent,
                    wire_frames,
                    epoch,
                }) => {
                    // Ignore a `Finished` from a pipeline we have since
                    // replaced (epoch mismatch).
                    if epoch == audio_epoch {
                        // The control-side clock is never updated in the
                        // split path (the wire task counts). Copy both the
                        // content position and the wire-frame count so
                        // `handle_audio_msg`'s 0-frame check still means
                        // "nothing was heard".
                        if let Some(active) = current_audio.as_mut() {
                            active.clock.frames_sent = frames_sent;
                            active.clock.wire_frames = wire_frames;
                        }
                        handle_audio_msg(
                            &mut WireSink::Split(&wire_cmd_tx),
                            Some(AudioMsg::Finished),
                            &mut current_audio,
                            bot_id,
                            store,
                            events,
                            &yt_cookie,
                            &bot_volume,
                        )
                        .await;
                    }
                }
                Some(WireEvent::SiblingClosed { epoch }) => {
                    if epoch == audio_epoch {
                        handle_audio_msg(
                            &mut WireSink::Split(&wire_cmd_tx),
                            None,
                            &mut current_audio,
                            bot_id,
                            store,
                            events,
                            &yt_cookie,
                            &bot_volume,
                        )
                        .await;
                    }
                }
                Some(WireEvent::SendFailed { error, epoch }) => {
                    if epoch == audio_epoch {
                        crate::voice_bug_report::record_send_audio_error(&error);
                        error!(error, "send_audio failed — tearing down pipeline");
                        audio::tear_down(&mut current_audio);
                        // PURA-261 — `failed: ` prefix so `LivenessTracker`
                        // records `last_error` and drops the `Playing` state.
                        let _ = events.send(BotEvent::AudioFinished {
                            reason: format!("failed: audio send error — {error}"),
                        });
                    }
                }
                Some(WireEvent::Dropped(reason)) => break ConnectedExit::Dropped(reason),
                None => break ConnectedExit::Dropped("wire task ended".into()),
            },
            cmd = rx.recv() => match cmd {
                Some(BotCommand::Disconnect) => {
                    if audio::tear_down(&mut current_audio) {
                        let _ = wire_cmd_tx.send(WireCmd::ClearAudio);
                        let _ = wire_cmd_tx.send(WireCmd::VoiceStop);
                        let _ = events.send(BotEvent::AudioFinished {
                            reason: "disconnect".into(),
                        });
                    }
                    break ConnectedExit::Disconnect;
                }
                Some(BotCommand::Shutdown) => {
                    if audio::tear_down(&mut current_audio) {
                        let _ = wire_cmd_tx.send(WireCmd::ClearAudio);
                        let _ = wire_cmd_tx.send(WireCmd::VoiceStop);
                        let _ = events.send(BotEvent::AudioFinished {
                            reason: "shutdown".into(),
                        });
                    }
                    break ConnectedExit::Shutdown;
                }
                Some(BotCommand::Connect) => {
                    debug!("Connect ignored — already online");
                }
                Some(BotCommand::JoinChannel(target)) => {
                    // `channel_move` on a `Split` sink cannot fail (it just
                    // enqueues a `WireCmd`); the wire task logs any real
                    // send error and emits a `BotEvent::Error`.
                    let _ = WireSink::Split(&wire_cmd_tx).channel_move(target);
                }
                Some(BotCommand::LeaveChannel) => {
                    let _ = events.send(BotEvent::LeftChannel);
                    if let Some(id) = *current_channel {
                        debug!(channel_id = id, "LeaveChannel — staying in current channel until WS-3 default-channel tracking lands");
                    }
                }
                Some(BotCommand::Audio(audio_cmd)) => {
                    handle_audio_command(
                        &mut WireSink::Split(&wire_cmd_tx),
                        audio_cmd,
                        &mut current_audio,
                        bot_id,
                        store,
                        events,
                        &yt_cookie,
                        &bot_volume,
                    )
                    .await;
                }
                Some(BotCommand::Queue(qc)) => {
                    handle_queue_command(bot_id, store, qc, events).await;
                }
                Some(BotCommand::SetCommandPolicy(p)) => set_policy(&policy, p),
                None => break ConnectedExit::Dropped("command channel closed".into()),
            },
        }
    };

    // Caller-driven exits: tell the wire task to clean-disconnect, then wait
    // for it so the disconnect actually flushed before the actor's state
    // machine moves on. On a `Dropped` exit the wire task has already
    // returned; dropping `wire_cmd_tx` lets a blocked `recv` fall through.
    match &exit {
        ConnectedExit::Disconnect => {
            let _ = wire_cmd_tx.send(WireCmd::Disconnect { shutdown: false });
        }
        ConnectedExit::Shutdown => {
            let _ = wire_cmd_tx.send(WireCmd::Disconnect { shutdown: true });
        }
        ConnectedExit::Dropped(_) => {}
    }
    drop(wire_cmd_tx);
    let _ = wire_handle.await;
    exit
}

/// Run one [`audio::CatchupBatch`] through [`handle_audio_msg`].
///
/// When `VOICE_INLINE_FLUSH` is off the batch is a single message and this
/// is the old one-message audio arm. When it is on, frames whose slot is
/// more than N periods old have already been dropped; each kept frame is
/// sent and flushed, and a send error stops the batch so a trailing
/// `Finished` is not treated as a clean end-of-stream.
#[allow(clippy::too_many_arguments)]
async fn drive_catchup_batch(
    batch: audio::CatchupBatch,
    con: &mut Connection,
    current_audio: &mut Option<ActiveAudio>,
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    events: &broadcast::Sender<BotEvent>,
    yt_cookie: &Arc<RwLock<Option<PathBuf>>>,
    bot_volume: &VolumeHandle,
) -> (&'static str, u64, u64) {
    let dropped = batch.dropped as u64;
    let mut kind = "frame";
    let mut wire_sent = 0u64;
    let mut stop = false;
    match batch.messages {
        audio::CatchupMessages::Single(msg) => {
            let is_frame = matches!(msg, AudioMsg::Frame { .. });
            let had_audio = current_audio.is_some();
            kind = handle_audio_msg(
                &mut WireSink::Direct(con),
                Some(msg),
                current_audio,
                bot_id,
                store,
                events,
                yt_cookie,
                bot_volume,
            )
            .await;
            if had_audio && is_frame {
                wire_sent = 1;
            }
        }
        audio::CatchupMessages::Multi(msgs) => {
            for msg in msgs {
                if stop {
                    break;
                }
                let is_frame = matches!(msg, AudioMsg::Frame { .. });
                let had_audio = current_audio.is_some();
                kind = handle_audio_msg(
                    &mut WireSink::Direct(con),
                    Some(msg),
                    current_audio,
                    bot_id,
                    store,
                    events,
                    yt_cookie,
                    bot_volume,
                )
                .await;
                if had_audio && is_frame {
                    wire_sent += 1;
                }
                if had_audio && current_audio.is_none() {
                    stop = true;
                }
            }
        }
    }
    // `batch.dropped` is the cap's count. A `CatchupDropped` still in
    // the messages was applied in `handle_audio_msg` and is not also
    // in `dropped`. Drops count before the first wire frame.
    if dropped > 0
        && let Some(active) = current_audio.as_mut()
    {
        let seek_base = active.seek_base_secs;
        let before = active.clock.frames_sent;
        let tick =
            audio::account_send_tick(&mut active.clock, &mut active.send_monitor, 0, dropped);
        note_content_progress(events, seek_base, before, tick.position);
    }
    if audio::inline_flush_is_enabled() {
        audio::maybe_log_inline_flush();
    }
    (kind, wire_sent, dropped)
}

/// PURA-154 — drain a message from the audio sibling task.
///
/// PURA-358 — returns a `&'static str` naming the message kind handled, so
/// the connected loop's stall watchdog can attribute a slow audio-arm
/// iteration (e.g. a `finished` that ran an ~11 s yt-dlp auto-advance, or
/// `send_audio` contention on a `frame`).
#[allow(clippy::too_many_arguments)]
async fn handle_audio_msg(
    wire: &mut WireSink<'_>,
    msg: Option<AudioMsg>,
    current_audio: &mut Option<ActiveAudio>,
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    events: &broadcast::Sender<BotEvent>,
    yt_cookie: &Arc<RwLock<Option<PathBuf>>>,
    bot_volume: &VolumeHandle,
) -> &'static str {
    let Some(msg) = msg else {
        // Sibling closed without `Finished`. Stop / Skip / Disconnect
        // already dropped `current_audio`; the sibling then returns
        // without `Finished` so an in-flight fallback is aborted. That
        // close is expected and must not emit a second `AudioFinished`.
        // A close while a pipeline is still installed is a hard stop.
        if audio::tear_down(current_audio) {
            warn!("audio sibling channel closed without Finished — tearing down");
            wire.clear_audio();
            wire.voice_stop_and_flush();
            let _ = events.send(BotEvent::AudioFinished {
                reason: "failed: audio pipeline channel closed unexpectedly".into(),
            });
        }
        return "sibling_closed";
    };
    match msg {
        AudioMsg::Frame {
            bytes, enqueued_at, ..
        } => {
            // PURA-389a — the send + its A/B/C timing happen inside this
            // `if let` so `active` (and its `send_monitor`) is borrowed only
            // here; `send_result` owns its data, freeing `current_audio` for
            // the teardown branch below.
            let send_result = if let Some(active) = current_audio.as_mut() {
                let started_at = active.started_at;
                let seek_base = active.seek_base_secs;
                let before = active.clock.frames_sent;
                // PURA-330 — the end-to-end latency milestone is the first
                // frame actually handed to `send_audio`, not the content
                // position (that also counts catch-up drops).
                //
                // PURA-347 / PURA-352 — progress follows the content
                // position, so a seek's `seek_base_secs` still offsets the
                // clock and a pause (no frames, no drops) does not move it.
                let tick =
                    audio::account_send_tick(&mut active.clock, &mut active.send_monitor, 1, 0);
                if tick.first_audible {
                    note_first_wire_frame(started_at, events);
                }
                note_content_progress(events, seek_base, before, tick.position);
                wire.send_opus_frame(&bytes, enqueued_at, &mut active.send_monitor)
            } else {
                Ok(())
            };
            if let Err(err) = send_result {
                crate::voice_bug_report::record_send_audio_error(&err);
                error!(?err, "send_audio failed — tearing down pipeline");
                audio::tear_down(current_audio);
                wire.clear_audio();
                // PURA-261 — `failed: ` prefix so `LivenessTracker`
                // surfaces this as the bot's `last_error` and the
                // synthesised `Playing` state drops.
                let _ = events.send(BotEvent::AudioFinished {
                    reason: format!("failed: audio send error — {err}"),
                });
            } else if audio::inline_flush_is_enabled()
                && let WireSink::Direct(con) = wire
            {
                audio::inline_flush(*con);
            }
            "frame"
        }
        AudioMsg::CatchupDropped(n) => {
            audio::note_catchup_drops(n);
            if let Some(active) = current_audio.as_mut() {
                let seek_base = active.seek_base_secs;
                let before = active.clock.frames_sent;
                let tick = audio::account_send_tick(
                    &mut active.clock,
                    &mut active.send_monitor,
                    0,
                    u64::from(n),
                );
                note_content_progress(events, seek_base, before, tick.position);
            }
            "catchup_dropped"
        }
        AudioMsg::PipelineEvent(PipelineEvent::NowPlaying { title, source }) => {
            apply_pipeline_now_playing(bot_id, store, events, title, source).await;
            "now_playing"
        }
        AudioMsg::PipelineEvent(PipelineEvent::Resolving { query, retrying }) => {
            // Reuse THE-927 `Resolving` so a warm retry keeps the
            // dashboard pill lit (and can show "retrying…" when the
            // flag is set). Chat already fires this on `!play yt:`;
            // this is the in-pipeline refresh.
            let _ = events.send(BotEvent::Resolving { query, retrying });
            "resolving"
        }
        AudioMsg::PipelineEvent(PipelineEvent::Warning(message)) => {
            warn!(%message, "audio pipeline warning");
            // PURA-314 — stash the cause so a 0-frame `Finished` can build a
            // specific failure reason (e.g. the yt-dlp cookie gate) instead
            // of the generic "check yt-dlp/ffmpeg logs".
            if let Some(active) = current_audio.as_mut() {
                active.last_diagnostic = Some(message.clone());
            }
            let _ = events.send(BotEvent::Error(BotError::Internal(format!(
                "audio pipeline: {message}"
            ))));
            "pipeline_warning"
        }
        AudioMsg::PipelineEvent(PipelineEvent::EndOfStream) => {
            // Informational — the sibling will follow with `Finished`
            // once the frame channel drains.
            debug!("audio pipeline end-of-stream");
            "end_of_stream"
        }
        AudioMsg::Finished => {
            wire.voice_stop_and_flush();
            // PURA-261 — nothing sent on the wire means the operator heard
            // no audio: yt-dlp / ffmpeg failed (bad URL, bot-gated video,
            // codec error), or every frame was dropped. `wire_frames`, not
            // the content position, is that check — drops move
            // `frames_sent` before the first send. Flag it with the
            // `failed: ` reason prefix so `LivenessTracker` records
            // `last_error` and the synthesised `Playing` state drops —
            // otherwise the bot reports `Playing` forever with the cause
            // log-only.
            let frames = current_audio
                .as_ref()
                .map(|a| a.clock.wire_frames)
                .unwrap_or(0);
            let diagnostic = current_audio
                .as_ref()
                .and_then(|a| a.last_diagnostic.clone());
            let reason = if frames == 0 {
                // PURA-314 — prefer the captured pipeline diagnostic (yt-dlp
                // cookie gate, private/unavailable video, …) so the UI's
                // `last_error` banner tells the operator *why* playback
                // failed and what to do. Fall back to the generic message
                // only when nothing classified the failure.
                let cause = diagnostic.unwrap_or_else(|| {
                    "audio pipeline produced 0 frames — check yt-dlp/ffmpeg logs".to_string()
                });
                warn!(
                    %cause,
                    "audio pipeline finished with 0 frames — yt-dlp or ffmpeg failed"
                );
                format!("failed: {cause}")
            } else {
                "end_of_stream".to_string()
            };
            audio::tear_down(current_audio);
            // Emit `AudioFinished` BEFORE the queue advance so it clears
            // `now_playing` / `last_error` ahead of any `NowPlaying` the
            // auto-advance fires for the next track (which must win).
            let _ = events.send(BotEvent::AudioFinished { reason });
            handle_queue_command(bot_id, store, QueueCommand::Advance, events).await;
            auto_start_pending_track(current_audio, store, bot_id, events, yt_cookie, bot_volume)
                .await;
            "finished"
        }
    }
}

/// PURA-154 — dispatch one `AudioCommand`. Returns once the requested
/// state mutation has happened; the actual streaming continues on the
/// sibling task.
#[allow(clippy::too_many_arguments)]
async fn handle_audio_command(
    wire: &mut WireSink<'_>,
    cmd: AudioCommand,
    current_audio: &mut Option<ActiveAudio>,
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    events: &broadcast::Sender<BotEvent>,
    yt_cookie: &Arc<RwLock<Option<PathBuf>>>,
    bot_volume: &VolumeHandle,
) {
    match cmd {
        AudioCommand::Play { source } => {
            // Direct Play bypasses the queue — the REST surface
            // (`/api/music-bots/{id}/play`) explicitly logs this case as
            // `track_id: None` (`audio_control.rs:65`). We tear down
            // any active pipeline and spawn a fresh one.
            //
            // PURA-190: emit at info-level so operators bisecting "did
            // Play even reach the supervisor?" can answer it with a
            // single grep against manager logs without enabling debug.
            // PURA-223 — read the current cookie path at play-time so a
            // UI-uploaded cookie takes effect without a manager restart.
            let cookie = yt_cookie.read().unwrap().clone();
            info!(?source, "AudioCommand::Play — spawning pipeline");
            // Match SkipNext when a play is already live. Dropping the
            // pipeline alone leaves the wire receiver (and the listener's
            // jitter buffer) in place, so the replacement's fresh pacer
            // stacks a second send-ahead lead on top of the first. Lead 0
            // still builds no pacer and sends no burst.
            if audio::tear_down(current_audio) {
                wire.clear_audio();
                wire.voice_stop_and_flush();
            }
            if let Err(err) =
                audio::start_pipeline(current_audio, &source, cookie, bot_volume).await
            {
                warn!(?err, "audio pipeline spawn failed");
                let _ = events.send(BotEvent::Error(BotError::Internal(format!(
                    "audio pipeline spawn: {err}"
                ))));
                return;
            }
            // Emit a NowPlaying so subscribers light up — the pipeline's
            // own NowPlaying lands later for ICY/yt-dlp metadata.
            let label = match &source {
                AudioSource::Url(u) => u.clone(),
                AudioSource::LibraryPath(p) => p.to_string_lossy().into_owned(),
            };
            let track = Track {
                id: TrackId(0),
                source,
                title: label,
                duration_secs: None,
                requested_by: None,
            };
            let _ = events.send(BotEvent::NowPlaying(track));
        }
        AudioCommand::Stop => {
            if audio::tear_down(current_audio) {
                wire.clear_audio();
                wire.voice_stop_and_flush();
                let _ = events.send(BotEvent::AudioFinished {
                    reason: "stopped".into(),
                });
            }
        }
        AudioCommand::Pause => {
            if let Some(active) = current_audio.as_ref() {
                active.set_paused(true);
            } else {
                debug!("Pause ignored — no active pipeline");
            }
        }
        AudioCommand::Resume => {
            if let Some(active) = current_audio.as_ref() {
                active.set_paused(false);
            } else {
                debug!("Resume ignored — no active pipeline");
            }
        }
        AudioCommand::SkipNext => {
            // Tear down the current pipeline, then advance the queue so
            // the post-advance head is the next track and auto-start it.
            let was_active = audio::tear_down(current_audio);
            if was_active {
                wire.clear_audio();
                wire.voice_stop_and_flush();
            }
            // PURA-261 — emit `AudioFinished` BEFORE the queue advance:
            // `LivenessTracker` clears `now_playing` on `AudioFinished`,
            // so the next track's `NowPlaying` (fired by the advance)
            // must come after it to win.
            let _ = events.send(BotEvent::AudioFinished {
                reason: "skipped".into(),
            });
            handle_queue_command(bot_id, store, QueueCommand::Advance, events).await;
            auto_start_pending_track(current_audio, store, bot_id, events, yt_cookie, bot_volume)
                .await;
        }
        AudioCommand::Seek { secs } => {
            // PURA-352 — re-spawn the decoder for the current track at the
            // offset, reusing the resolved stream URL (no yt-dlp re-run).
            match audio::seek_to(current_audio, secs, bot_volume).await {
                Ok(true) => {
                    info!(secs, "AudioCommand::Seek — re-spawned pipeline at offset");
                    // Flush the wire so the TS jitter buffer drops the gap
                    // between the old and the post-seek frames cleanly.
                    wire.voice_stop_and_flush();
                    // Snap the FE progress clock to the seek target now —
                    // the next `Progress` tick (offset + frames/50) only
                    // lands a second into the post-seek pre-buffer.
                    let _ = events.send(BotEvent::Progress { elapsed_secs: secs });
                }
                Ok(false) => {
                    debug!(
                        secs,
                        "Seek ignored — no active pipeline or track not yet seekable"
                    );
                }
                Err(err) => {
                    warn!(?err, "seek pipeline respawn failed");
                    let _ =
                        events.send(BotEvent::Error(BotError::Internal(format!("seek: {err}"))));
                }
            }
        }
        AudioCommand::SetVolume(gain) => {
            // PURA-351 — apply the operator's output gain. `bot_volume` is
            // the shared handle every pipeline this bot spawns holds a
            // clone of, so the change lands on the live track immediately
            // and is inherited by every later track and reconnect. No
            // pipeline need be active — the value is staged for next play.
            bot_volume.set(gain);
            info!(gain = bot_volume.get(), "AudioCommand::SetVolume applied");
        }
        // SkipPrev / NowPlaying don't have pipeline support yet — leave
        // them on the stub path so REST/UI subscribers see a
        // dispatched-but-unsupported event.
        other => emit_audio_stub(events, &other),
    }
}

/// PURA-154 — if the queue has a head and no pipeline is currently
/// spawned, start one for the head track. Returns `true` when a
/// pipeline was started.
async fn auto_start_pending_track(
    current_audio: &mut Option<ActiveAudio>,
    store: &Arc<dyn MusicBotStore>,
    bot_id: BotId,
    events: &broadcast::Sender<BotEvent>,
    yt_cookie: &Arc<RwLock<Option<PathBuf>>>,
    bot_volume: &VolumeHandle,
) -> bool {
    if current_audio.is_some() {
        return false;
    }
    let next = match store.queue_current(bot_id).await {
        Ok(Some(track)) => track,
        Ok(None) => return false,
        Err(err) => {
            emit_store_error(events, "queue_current", err);
            return false;
        }
    };
    let cookie = yt_cookie.read().unwrap().clone();
    if let Err(err) = audio::start_pipeline(current_audio, &next.source, cookie, bot_volume).await {
        warn!(?err, "auto-start audio pipeline failed");
        // PURA-340 — emit `AudioFinished` with the `failed: ` prefix, not
        // a bare `Error`. Every caller of this function (chat `!play`,
        // `!radio`, `!skip`, and the queue auto-advance after a track
        // ends) has already emitted a `NowPlaying` for the head track, so
        // a bare `Error` — which `LivenessTracker` ignores — would leave
        // the bot reporting `playing` forever. `AudioFinished` clears
        // `now_playing` and records the cause as `last_error`, the same
        // contract a 0-frame pipeline finish uses.
        let _ = events.send(BotEvent::AudioFinished {
            reason: format!("failed: audio pipeline spawn — {err}"),
        });
        return false;
    }
    true
}

/// Translate a `StreamItem` into "we are now in channel X if you care".
/// Anything else is logged at debug.
fn handle_stream_item(item: StreamItem, con: &Connection) -> Option<ChannelId> {
    match item {
        StreamItem::BookEvents(_) => {
            // The book has been updated; pull the own client's current
            // channel off it so we always reflect the authoritative
            // server state.
            let book = con.get_state().ok()?;
            let own = book.clients.get(&book.own_client)?;
            Some(own.channel.0)
        }
        StreamItem::DisconnectedTemporarily(reason) => {
            warn!(?reason, "temporary disconnect — tsclientlib will retry");
            None
        }
        StreamItem::IdentityLevelIncreasing(level) => {
            info!(level, "server requires higher identity — upgrading");
            None
        }
        StreamItem::IdentityLevelIncreased => {
            info!("identity upgraded — handshake will resume");
            None
        }
        other => {
            debug!(?other, "stream item");
            None
        }
    }
}

/// Build + send the channel-move command. The bookkeeping crate generates
/// `Client::set_channel(ChannelId) -> OutClientMovePart`; the
/// `OutCommandExt::send` trait turns the `Out…Part` into bytes on the wire.
fn send_channel_move(con: &mut Connection, target: ChannelId) -> Result<()> {
    let book = con.get_state().context("connection has no book yet")?;
    let own = book
        .clients
        .get(&book.own_client)
        .context("own client not present in book")?;
    let cmd = own.client_move(TsChannelId(target));
    cmd.send(con).context("OutCommandExt::send (client-move)")?;
    Ok(())
}

/// Run the handshake. On success returns the live connection plus the
/// initial channel ID and the bot's own client ID for the
/// `BotEvent::Connected` payload.
async fn attempt_connect(config: &BotConfig) -> Result<(Connection, ClientId, ChannelId)> {
    let identity = load_or_create_identity(&config.identity_path)
        .await
        .context("load_or_create_identity")?;

    let mut con = Connection::build(config.server_addr.as_str())
        .name(config.name.clone())
        .identity(identity)
        .log_commands(false)
        .log_packets(false)
        .log_udp_packets(false)
        .connect()
        .context("Connection::build()")?;

    let connected = wait_for_connected(&mut con, config.handshake_timeout)
        .await
        .context("handshake driver")?;
    if !connected {
        anyhow::bail!(
            "handshake did not complete within {:?} — fixture up?",
            config.handshake_timeout
        );
    }

    // The first `BookEvents` resolves `wait_for_connected`, but the
    // book's `clients[own_client]` entry may still be in flight — TS6
    // sends the `clientlist` notification a few packets after
    // `InitServer`. Drive the event stream briefly until the entry
    // shows up so callers always get an authoritative `default_channel`
    // (`channeltree.rs` upstream sleeps 1 s for the same reason).
    let (own_id, default_channel) = wait_for_own_client(&mut con, Duration::from_secs(2)).await?;

    Ok((con, own_id, default_channel))
}

/// Drain the event stream until the bot's own `Client` entry appears in
/// the book (or `timeout` fires). Returns the own `ClientId` plus the
/// channel the server placed us in.
async fn wait_for_own_client(
    con: &mut Connection,
    timeout: Duration,
) -> Result<(ClientId, ChannelId)> {
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        if let Some(pair) = read_own_client(con) {
            return Ok(pair);
        }
        // Same borrow-checker dance as `run_connected_loop`: the events
        // stream holds `&mut con`, so build it inline as the select arm
        // and let it drop before the next iteration peeks at the book.
        tokio::select! {
            biased;
            _ = &mut deadline => {
                anyhow::bail!(
                    "post-handshake: own client never appeared in book within {timeout:?}"
                );
            }
            ev = async { con.events().next().await } => match ev {
                Some(Ok(_)) => continue,
                Some(Err(err)) => {
                    return Err(anyhow::anyhow!(
                        "stream error while waiting for own client: {err}"
                    ));
                }
                None => anyhow::bail!("stream ended before own client appeared in book"),
            }
        }
    }
}

/// Read the own client + its current channel out of the connection
/// book. Returns `None` if the book exists but the entry is not present
/// yet (the typical post-handshake transient).
fn read_own_client(con: &Connection) -> Option<(ClientId, ChannelId)> {
    let book = con.get_state().ok()?;
    let own = book.clients.get(&book.own_client)?;
    Some((book.own_client, own.channel.0))
}

/// Send a clean `clientdisconnect` message and let the stream drain so
/// the server processes it. Mirrors `ts6-voice-prototype`'s tear-down.
async fn clean_disconnect(con: &mut Connection, reason: &str) {
    if let Err(err) = con.disconnect(
        DisconnectOptions::new()
            .reason(Reason::Clientdisconnect)
            .message(reason.to_string()),
    ) {
        warn!(?err, "disconnect command failed (non-fatal)");
    }
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    let drain = con.events();
    tokio::pin!(drain);
    while Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(250), drain.next()).await {
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => continue,
        }
    }
}

fn transition(state: &mut BotState, to: BotState, events: &broadcast::Sender<BotEvent>) {
    match state.transition(to) {
        Ok(new) => {
            let from = *state;
            *state = new;
            let _ = events.send(BotEvent::StateChanged { from, to });
        }
        Err(err) => {
            error!(?err, "illegal state transition — staying put");
            let _ = events.send(BotEvent::Error(BotError::Internal(format!(
                "illegal transition: {err}"
            ))));
        }
    }
}

/// Why a reconnect/handshake sleep returned early.
enum BackoffWait {
    /// The full delay elapsed. Caller retries.
    Elapsed,
    /// `Shutdown` arrived. Caller exits after the disconnect transitions.
    Shutdown,
    /// `Disconnect` arrived. Caller lands in `Disconnected` and keeps running.
    Disconnect,
    /// Command channel closed.
    Closed,
}

/// Sleep `delay`, but keep reading the command channel.
///
/// `Disconnect` and `Shutdown` return immediately. Queue commands are
/// applied and the remaining delay continues, so a staged queue does not
/// cancel the backoff or the retry. Retry limits are unchanged: this only
/// makes the existing sleep interruptible.
async fn wait_backoff(
    delay: Duration,
    rx: &mut mpsc::Receiver<BotCommand>,
    events: &broadcast::Sender<BotEvent>,
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    state: BotState,
) -> BackoffWait {
    let deadline = Instant::now() + delay;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return BackoffWait::Elapsed;
        }
        tokio::select! {
            biased;
            cmd = rx.recv() => match cmd {
                None => return BackoffWait::Closed,
                Some(BotCommand::Shutdown) => return BackoffWait::Shutdown,
                Some(BotCommand::Disconnect) => return BackoffWait::Disconnect,
                Some(BotCommand::Connect) => {
                    debug!("Connect ignored during backoff");
                }
                Some(BotCommand::Queue(qc)) => {
                    handle_queue_command(bot_id, store, qc, events).await;
                }
                Some(other) => emit_rejected(events, &other, state),
            },
            _ = tokio::time::sleep(remaining) => return BackoffWait::Elapsed,
        }
    }
}

/// `Connecting` → `Disconnecting` → `Disconnected` for a handshake that
/// never completed. There is no socket to close.
fn finish_connect_abort(
    state: &mut BotState,
    events: &broadcast::Sender<BotEvent>,
    shutdown: bool,
) {
    transition(state, BotState::Disconnecting, events);
    transition(state, BotState::Disconnected, events);
    let _ = events.send(BotEvent::Disconnected {
        kind: if shutdown {
            DisconnectKind::ShutdownRequested
        } else {
            DisconnectKind::Clean
        },
        reason: if shutdown { "shutdown" } else { "disconnect" }.into(),
    });
}

fn emit_rejected(events: &broadcast::Sender<BotEvent>, cmd: &BotCommand, state: BotState) {
    let label = command_label(cmd);
    warn!(
        command = label,
        ?state,
        "command rejected for current state"
    );
    let _ = events.send(BotEvent::Error(BotError::CommandRejected {
        command: label.into(),
        state,
    }));
}

/// PURA-121 WS-3 — translate a `QueueCommand` into store mutations and
/// post-mutation `BotEvent`s. Shared by the `Disconnected` branch (for
/// pre-connect queue staging) and the connected loop (for in-session
/// mutations + auto-advance).
async fn handle_queue_command(
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    cmd: QueueCommand,
    events: &broadcast::Sender<BotEvent>,
) {
    match cmd {
        QueueCommand::Enqueue(track) => {
            let was_empty = store
                .queue_peek(bot_id)
                .await
                .map(|q| q.is_empty())
                .unwrap_or(false);
            match store.queue_enqueue(bot_id, track).await {
                Ok(track) => {
                    emit_queue_changed(store, bot_id, events).await;
                    if was_empty {
                        let _ = events.send(BotEvent::NowPlaying(track));
                    }
                }
                Err(err) => emit_store_error(events, "queue_enqueue", err),
            }
        }
        QueueCommand::EnqueuePlaylist(name) => {
            let was_empty = store
                .queue_peek(bot_id)
                .await
                .map(|q| q.is_empty())
                .unwrap_or(false);
            match store.enqueue_playlist(bot_id, &name).await {
                Ok(stamped) => {
                    emit_queue_changed(store, bot_id, events).await;
                    if let Some(first) = stamped.into_iter().next().filter(|_| was_empty) {
                        let _ = events.send(BotEvent::NowPlaying(first));
                    }
                }
                Err(err) => emit_store_error(events, "enqueue_playlist", err),
            }
        }
        QueueCommand::Remove(id) => {
            let head_before = store.queue_current(bot_id).await.ok().flatten();
            let removed_head = head_before.as_ref().map(|t| t.id) == Some(id);
            match store.queue_remove(bot_id, id).await {
                Ok(true) => {
                    emit_queue_changed(store, bot_id, events).await;
                    if removed_head {
                        emit_head_change(store, bot_id, events).await;
                    }
                }
                Ok(false) => {
                    debug!(?id, "queue_remove no-op — id not in queue");
                }
                Err(err) => emit_store_error(events, "queue_remove", err),
            }
        }
        QueueCommand::Reorder(order) => {
            let head_before = store
                .queue_current(bot_id)
                .await
                .ok()
                .flatten()
                .map(|t| t.id);
            match store.queue_reorder(bot_id, order).await {
                Ok(()) => {
                    emit_queue_changed(store, bot_id, events).await;
                    let head_after = store.queue_current(bot_id).await.ok().flatten();
                    if head_after.as_ref().map(|t| t.id) != head_before {
                        if let Some(track) = head_after {
                            let _ = events.send(BotEvent::NowPlaying(track));
                        } else {
                            let _ = events.send(BotEvent::QueueEmpty);
                        }
                    }
                }
                Err(err) => emit_store_error(events, "queue_reorder", err),
            }
        }
        QueueCommand::Clear => {
            let was_non_empty = store
                .queue_peek(bot_id)
                .await
                .map(|q| !q.is_empty())
                .unwrap_or(false);
            match store.queue_clear(bot_id).await {
                Ok(()) => {
                    emit_queue_changed(store, bot_id, events).await;
                    if was_non_empty {
                        let _ = events.send(BotEvent::QueueEmpty);
                    }
                }
                Err(err) => emit_store_error(events, "queue_clear", err),
            }
        }
        QueueCommand::Advance => match store.queue_dequeue_head(bot_id).await {
            Ok(_popped) => {
                emit_queue_changed(store, bot_id, events).await;
                emit_head_change(store, bot_id, events).await;
            }
            Err(err) => emit_store_error(events, "queue_dequeue_head", err),
        },
    }
}

async fn emit_queue_changed(
    store: &Arc<dyn MusicBotStore>,
    bot_id: BotId,
    events: &broadcast::Sender<BotEvent>,
) {
    let queue: Vec<Track> = store.queue_peek(bot_id).await.unwrap_or_default();
    let current = queue.first().cloned();
    let _ = events.send(BotEvent::QueueChanged {
        len: queue.len(),
        current,
    });
}

/// Emit `NowPlaying(new_head)` if the queue still has a head, else
/// `QueueEmpty`. Called after every op that may have changed the head.
async fn emit_head_change(
    store: &Arc<dyn MusicBotStore>,
    bot_id: BotId,
    events: &broadcast::Sender<BotEvent>,
) {
    match store.queue_current(bot_id).await {
        Ok(Some(track)) => {
            let _ = events.send(BotEvent::NowPlaying(track));
        }
        Ok(None) => {
            let _ = events.send(BotEvent::QueueEmpty);
        }
        Err(err) => emit_store_error(events, "queue_current", err),
    }
}

/// Apply a pipeline `NowPlaying` title (ICY `StreamTitle`, or a
/// non-empty title from warm / subprocess resolve).
///
/// When a queue head exists, write the title back onto that track and
/// re-emit `QueueChanged` + `NowPlaying` so SSE / REST / `!np` all see
/// the resolved name instead of the pasted URL. Play-without-queue
/// (REST `/play`) still synthesizes an ephemeral `Track` with id=0 —
/// the same shape ICY used before there was a store to fill.
async fn apply_pipeline_now_playing(
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    events: &broadcast::Sender<BotEvent>,
    title: String,
    source: String,
) {
    let title = title.trim();
    if title.is_empty() {
        return;
    }
    // Only rewrite the store when the pipeline event is for the current
    // head. Direct Play bypasses the queue; a leftover queued track must
    // not pick up that Play's resolved title.
    let head_matches = match store.queue_current(bot_id).await {
        Ok(Some(head)) => matches!(&head.source, AudioSource::Url(u) if u == &source),
        Ok(None) => false,
        Err(err) => {
            emit_store_error(events, "queue_current", err);
            false
        }
    };
    if head_matches {
        match store.queue_set_head_title(bot_id, title.to_string()).await {
            Ok(Some(track)) => {
                emit_queue_changed(store, bot_id, events).await;
                let _ = events.send(BotEvent::NowPlaying(track));
                return;
            }
            Ok(None) => {}
            Err(err) => {
                emit_store_error(events, "queue_set_head_title", err);
                return;
            }
        }
    }
    // No matching queue head — ephemeral `Track` (direct Play, or ICY
    // before anything is queued). id=0 marks "not a queue entry".
    let track = Track {
        id: TrackId(0),
        source: AudioSource::Url(source),
        title: title.to_string(),
        duration_secs: None,
        requested_by: None,
    };
    let _ = events.send(BotEvent::NowPlaying(track));
}

fn emit_store_error(events: &broadcast::Sender<BotEvent>, op: &str, err: StoreError) {
    warn!(op, ?err, "store op failed");
    let _ = events.send(BotEvent::Error(BotError::Store {
        op: op.into(),
        message: err.to_string(),
    }));
}

/// PURA-154 — stub for audio sub-commands the pipeline doesn't cover
/// today. Only `SkipPrev` / `NowPlaying` route through here; Play / Stop /
/// Pause / Resume / SkipNext / SetVolume (PURA-351) flow into the real
/// pipeline dispatch in `handle_audio_command`.
fn emit_audio_stub(events: &broadcast::Sender<BotEvent>, cmd: &AudioCommand) {
    let label = match cmd {
        AudioCommand::SkipPrev => "SkipPrev".into(),
        AudioCommand::NowPlaying(s) => format!("NowPlaying({s})"),
        // The wired-up commands should never land here; if they do,
        // it's a routing bug — log loudly.
        other => {
            error!(
                ?other,
                "emit_audio_stub reached for a wired audio command — routing bug"
            );
            format!("{other:?}")
        }
    };
    debug!(command = %label, "audio command not yet supported");
    let _ = events.send(BotEvent::Error(BotError::AudioNotImplemented(label)));
}

/// Public re-export so callers can build a `Bot` actor directly without
/// going through the supervisor (used in unit tests).
#[allow(dead_code)]
pub(crate) fn arc_for_tests<T>(t: T) -> Arc<T> {
    Arc::new(t)
}

/// PURA-122 WS-4 — one chat line we'll feed through the parser, paired
/// with the invoker's name for debug-logging context.
struct ChatLine {
    invoker: String,
    invoker_id: u16,
    text: String,
    origin: ChatOrigin,
    /// The invoker's server groups as this bot's client list had them
    /// when the line arrived, for the command gate. `None` when the
    /// invoker was not on the list. Read here because in the split loop
    /// only the wire task holds the connection book.
    caller: Option<Caller>,
}

/// Where a chat line reached this bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatOrigin {
    /// Channel chat in this bot's own channel: the bot's own command.
    Channel,
    /// A summon line sent to this bot as a private message, a poke, or
    /// server chat. `caller_here` is true when the sender sits in this
    /// bot's channel, where channel chat is the way to ask this bot.
    Summon { caller_here: bool },
}

/// Pluck out incoming chat lines from a `BookEvents` `StreamItem`:
/// - **Channel** chat is this bot's command, as before summon existed.
/// - **Private message, poke, or server chat** is kept only when it is a
///   summon line (`!play` / `!radio`). The bot does not play it; it is
///   handed to the summon director.
/// - **Invoker**: skip the bot's own client id, otherwise the bot would
///   parse its own replies if a reply ever started with `!`.
///
/// Returns an empty `Vec` for non-`BookEvents` items and for items that
/// carried no such chat — the common case stays cheap.
fn extract_channel_chat(item: &StreamItem, con: &Connection) -> Vec<ChatLine> {
    let StreamItem::BookEvents(events) = item else {
        return Vec::new();
    };
    let book = con.get_state().ok();
    let own_client_id = book.map(|book| book.own_client);
    let own_channel =
        book.and_then(|book| book.clients.get(&book.own_client).map(|own| own.channel.0));
    let mut out = Vec::new();
    for ev in events {
        let BookEvent::Message {
            target,
            invoker,
            message,
        } = ev
        else {
            continue;
        };
        if Some(invoker.id) == own_client_id {
            continue;
        }
        let origin = match target {
            MessageTarget::Channel => ChatOrigin::Channel,
            MessageTarget::Server | MessageTarget::Client(_) | MessageTarget::Poke(_) => {
                if !crate::summon::is_summon_line(message) {
                    continue;
                }
                let caller_channel = book
                    .and_then(|book| book.clients.get(&invoker.id).map(|client| client.channel.0));
                ChatOrigin::Summon {
                    caller_here: caller_channel.is_some() && caller_channel == own_channel,
                }
            }
        };
        // Only a `!` line can be a command; skip the lookup otherwise.
        let caller = if message.trim_start().starts_with('!') {
            book.and_then(|book| Caller::from_book(book, invoker.id.0))
        } else {
            None
        };
        out.push(ChatLine {
            invoker: invoker.name.clone(),
            invoker_id: invoker.id.0,
            text: message.clone(),
            origin,
            caller,
        });
    }
    out
}

/// Parse a chat line, then either dispatch it (real command) or send a
/// short error reply (parse error with a user-visible cause). Empty /
/// unknown lines are silently dropped per the issue spec.
///
/// PURA-340 — a queue-mutating command (`!play` / `!radio` / `!skip` /
/// `!stop`) returns a [`chat::ChatAudioAction`]; this function applies it
/// to the live pipeline. Before the fix the chat bridge had no path to
/// `current_audio` at all, so chat `!play` could only ever enqueue.
#[allow(clippy::too_many_arguments)]
async fn dispatch_chat_line(
    wire: &mut WireSink<'_>,
    current_audio: &mut Option<ActiveAudio>,
    bot_id: BotId,
    server: &str,
    store: &Arc<dyn MusicBotStore>,
    events: &broadcast::Sender<BotEvent>,
    yt_cookie: &Arc<RwLock<Option<PathBuf>>>,
    yt_api_key: &Arc<RwLock<Option<String>>>,
    bot_volume: &VolumeHandle,
    policy: &PolicyCell,
    msg: &ChatLine,
) {
    if let ChatOrigin::Summon { caller_here } = msg.origin {
        // Not this bot's command. Someone in another channel asked for a
        // temporary client; one in this channel uses channel chat.
        info!(
            invoker = %msg.invoker,
            caller_here,
            "summon line heard by a saved bot"
        );
        if caller_here {
            crate::summon::saved_bot_claims_line(server, msg.invoker_id, &msg.text);
        } else {
            crate::summon::saved_bot_heard_crossing(server, msg.invoker_id, &msg.text);
        }
        return;
    }
    match chat::parse(&msg.text) {
        Ok(parsed) => {
            // PURA-330 — INFO so the chat-command-received timestamp is in
            // the manager log without enabling debug. This is stage 0 of
            // the `!play` → first-audio latency breakdown: the gap between
            // this line and `AudioCommand::Play — spawning pipeline` is
            // the command-dispatch latency the issue calls out as
            // previously unmeasured.
            info!(target: "music_bot_latency", invoker = %msg.invoker, command = ?parsed, "chat command received");
            // This bot plays its own channel's `!play`. The panel's copy of
            // the same line must not summon a second client in here.
            crate::summon::saved_bot_claims_line(server, msg.invoker_id, &msg.text);
            // PURA-396 — `chat::handle_command` is `Connection`-free; the
            // reply rides the `WireSink` (a direct `send_reply`, or a
            // `WireCmd::ChatReply` to the wire task in the split path).
            // THE-948 — read the live API key from the `RwLock` at dispatch
            // time so a key saved in `/settings` takes effect without a
            // restart; `None`/empty falls back to the `ytsearch1:` path.
            let api_key = yt_api_key.read().unwrap().clone();
            // Control commands need the invoker to pass the bot's policy;
            // `handle_chat` refuses with a reply that says why.
            let policy = crate::perms::read_policy(policy);
            let (reply, action) = chat::handle_chat(
                bot_id,
                store,
                events,
                parsed,
                api_key.as_deref(),
                &policy,
                msg.caller.as_ref(),
            )
            .await;
            wire.chat_reply(reply);
            apply_chat_audio_action(
                wire,
                current_audio,
                bot_id,
                store,
                events,
                yt_cookie,
                bot_volume,
                action,
            )
            .await;
        }
        Err(err) => {
            debug!(invoker = %msg.invoker, line = %msg.text, ?err, "chat parse outcome");
            if let Some(reply) = chat::parse_error_reply(&err) {
                wire.chat_reply(reply);
            }
        }
    }
}

/// PURA-340 — execute the [`chat::ChatAudioAction`] a chat command
/// produced. The chat bridge mutates the queue and decides *what* should
/// happen to playback; only the connected loop owns `current_audio`, so
/// the actual pipeline spawn / teardown happens here.
#[allow(clippy::too_many_arguments)]
async fn apply_chat_audio_action(
    wire: &mut WireSink<'_>,
    current_audio: &mut Option<ActiveAudio>,
    bot_id: BotId,
    store: &Arc<dyn MusicBotStore>,
    events: &broadcast::Sender<BotEvent>,
    yt_cookie: &Arc<RwLock<Option<PathBuf>>>,
    bot_volume: &VolumeHandle,
    action: chat::ChatAudioAction,
) {
    use chat::ChatAudioAction;
    match action {
        ChatAudioAction::None => {}
        ChatAudioAction::Pause => {
            // PURA-353 — `!pause` parks the live pipeline's sibling, the
            // same `watch` flip the REST `pause_bot` control uses via
            // `AudioCommand::Pause`. A no-op when nothing is playing.
            if let Some(active) = current_audio.as_ref() {
                active.set_paused(true);
            } else {
                debug!("chat !pause ignored — no active pipeline");
            }
        }
        ChatAudioAction::Resume => {
            if let Some(active) = current_audio.as_ref() {
                active.set_paused(false);
            } else {
                debug!("chat !resume ignored — no active pipeline");
            }
        }
        ChatAudioAction::SetVolume(gain) => {
            // PURA-351 — `!vol` lowers here. Same shared handle the REST
            // `SetVolume` command and every pipeline use; applies live.
            bot_volume.set(gain);
            info!(gain = bot_volume.get(), "chat !vol applied");
        }
        ChatAudioAction::StartIfIdle => {
            // `!play` — start the queue head. A no-op when a pipeline is
            // already live: the enqueued track stays queued and plays
            // when the current one finishes (`AudioMsg::Finished` →
            // `auto_start_pending_track`).
            auto_start_pending_track(current_audio, store, bot_id, events, yt_cookie, bot_volume)
                .await;
        }
        ChatAudioAction::RestartHead => {
            // `!radio` / `!skip` replaced the queue head. Tear the old
            // pipeline down WITHOUT emitting `AudioFinished`: the chat
            // handler already emitted `NowPlaying` for the new head, and
            // `AudioFinished` would clear that fresh `now_playing`.
            if audio::tear_down(current_audio) {
                wire.clear_audio();
                wire.voice_stop_and_flush();
                debug!("chat command replaced the queue head — restarting pipeline");
            }
            auto_start_pending_track(current_audio, store, bot_id, events, yt_cookie, bot_volume)
                .await;
        }
        ChatAudioAction::StopPlayback => {
            // `!stop` / `!skip` past the last track. The chat handler
            // already drained the queue; tear the pipeline down and emit
            // `AudioFinished` so `LivenessTracker` drops the `Playing`
            // state. Mirrors `AudioCommand::Stop`.
            if audio::tear_down(current_audio) {
                wire.clear_audio();
                wire.voice_stop_and_flush();
                let _ = events.send(BotEvent::AudioFinished {
                    reason: "stopped".into(),
                });
            }
        }
    }
}

// One-shot "this connect succeeds" flag for the online-disconnect test.
// The actor runs on the test's current-thread runtime, so a thread-local
// is the right scope.
#[cfg(test)]
std::thread_local! {
    static SCRIPTED_ONLINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn consume_scripted_online() -> bool {
    SCRIPTED_ONLINE.with(|flag| flag.replace(false))
}

/// Clears the flag on drop so a panicked test cannot leak it onto the
/// next test that reuses the thread.
#[cfg(test)]
struct ScriptedOnlineGuard;

#[cfg(test)]
impl Drop for ScriptedOnlineGuard {
    fn drop(&mut self) {
        SCRIPTED_ONLINE.with(|flag| flag.set(false));
    }
}

#[cfg(test)]
fn arm_scripted_online() -> ScriptedOnlineGuard {
    SCRIPTED_ONLINE.with(|flag| flag.set(true));
    ScriptedOnlineGuard
}

/// Test double for the connected loop's command arm. Returns the same
/// [`ConnectedExit`] a manual Disconnect or Shutdown produces. Does not
/// touch the real connected loop.
#[cfg(test)]
async fn wait_for_scripted_online_command(rx: &mut mpsc::Receiver<BotCommand>) -> ConnectedExit {
    loop {
        match rx.recv().await {
            Some(BotCommand::Disconnect) => return ConnectedExit::Disconnect,
            Some(BotCommand::Shutdown) => return ConnectedExit::Shutdown,
            Some(BotCommand::Connect) => debug!("Connect ignored — already online"),
            None => return ConnectedExit::Dropped("scripted online channel closed".into()),
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{InMemoryMusicBotStore, NewTrack};

    /// PURA-340 regression — the second half of the chat `!play` fix.
    /// `chat::dispatch` returns `StartIfIdle`; the connected loop applies
    /// it by calling `auto_start_pending_track`, which must turn a queued
    /// head into a live pipeline when the bot is idle. The bug was that
    /// nothing ever called this after a chat enqueue, so an idle bot's
    /// `!play` produced no audio.
    ///
    /// Uses the `synthetic://` source seam so a real pipeline spawns with
    /// no network / yt-dlp (see `audio::source_to_spec`).
    #[tokio::test]
    async fn auto_start_spawns_pipeline_for_queued_head() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let bot_id = BotId(1);
        store
            .queue_enqueue(
                bot_id,
                NewTrack {
                    source: AudioSource::Url(
                        "synthetic://?hz=440&duration_ms=200&amplitude=0.5".into(),
                    ),
                    title: "test tone".into(),
                    duration_secs: None,
                    requested_by: None,
                },
            )
            .await
            .expect("enqueue synthetic head");

        let (events, _rx) = broadcast::channel(64);
        let yt_cookie: Arc<RwLock<Option<PathBuf>>> = Arc::new(RwLock::new(None));
        let mut current_audio: Option<ActiveAudio> = None;

        let started = auto_start_pending_track(
            &mut current_audio,
            &store,
            bot_id,
            &events,
            &yt_cookie,
            &VolumeHandle::default(),
        )
        .await;
        assert!(
            started,
            "an idle bot with a queued head must spawn a pipeline"
        );
        assert!(
            current_audio.is_some(),
            "current_audio must hold the live pipeline after a spawn",
        );

        // Idempotency: a second call must not spawn a competing pipeline
        // while one is already running — this is what makes `StartIfIdle`
        // safe to return from `!play` unconditionally.
        let again = auto_start_pending_track(
            &mut current_audio,
            &store,
            bot_id,
            &events,
            &yt_cookie,
            &VolumeHandle::default(),
        )
        .await;
        assert!(!again, "no second pipeline while one is already live");
    }

    /// An idle bot with an empty queue has nothing to start — `!play`
    /// that failed to resolve must not leave a phantom pipeline.
    #[tokio::test]
    async fn auto_start_is_a_noop_on_empty_queue() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let (events, _rx) = broadcast::channel(64);
        let yt_cookie: Arc<RwLock<Option<PathBuf>>> = Arc::new(RwLock::new(None));
        let mut current_audio: Option<ActiveAudio> = None;

        let started = auto_start_pending_track(
            &mut current_audio,
            &store,
            BotId(1),
            &events,
            &yt_cookie,
            &VolumeHandle::default(),
        )
        .await;
        assert!(!started);
        assert!(current_audio.is_none());
    }

    /// PURA-358 — `command_label` is the stable name the connected-loop
    /// stall watchdog and rejected-command logging report. Every
    /// `BotCommand` variant must map to its expected label so a logged
    /// `connected_loop_stall arm=command` is unambiguous.
    #[test]
    fn command_label_covers_every_variant() {
        let cases: [(BotCommand, &str); 7] = [
            (BotCommand::Connect, "Connect"),
            (BotCommand::Disconnect, "Disconnect"),
            (BotCommand::JoinChannel(0), "JoinChannel"),
            (BotCommand::LeaveChannel, "LeaveChannel"),
            (BotCommand::Shutdown, "Shutdown"),
            (BotCommand::Audio(AudioCommand::Stop), "Audio"),
            (BotCommand::Queue(QueueCommand::Clear), "Queue"),
        ];
        for (cmd, expect) in cases {
            assert_eq!(command_label(&cmd), expect);
        }
    }

    /// PURA-358 — the stall watchdog must fire *below* the 20 ms audio-frame
    /// cadence. A threshold at or above the cadence would only log a stall
    /// after it had already gapped the wire, defeating the early-warning
    /// intent that lets an operator attribute a `frame_underrun`.
    #[test]
    fn loop_stall_warn_is_below_the_frame_cadence() {
        assert!(
            LOOP_STALL_WARN < Duration::from_millis(20),
            "a stall watchdog at/above the 20 ms frame cadence cannot warn early",
        );
        // `log_loop_stall`'s detail closure must not run on a fast iteration.
        let cell = std::cell::Cell::new(false);
        log_loop_stall("event", Instant::now(), || {
            cell.set(true);
            String::new()
        });
        assert!(
            !cell.get(),
            "a sub-threshold iteration must not even format the stall detail",
        );
    }

    /// Send-loop proof of `VOICE_INLINE_FLUSH`, on the wire task's select
    /// (the loop that owns the connection and polls `events()`). A scripted
    /// connection records enqueue, direct flush, and the events-poll write.
    /// The tokio clock is paused; the test waits on yields, not sleeps.
    #[test]
    fn wire_send_loop_flush_order_follows_the_inline_flag() {
        let _lock = audio::lock_flush_test_globals();
        struct ClearOverride;
        impl Drop for ClearOverride {
            fn drop(&mut self) {
                audio::set_inline_flush_override(None);
            }
        }
        let _clear = ClearOverride;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("paused runtime");
        let off = rt.block_on(drive_wire_frame(false));
        let on = rt.block_on(drive_wire_frame(true));
        assert_flush_off(&off);
        assert_flush_on(&on);
    }

    /// Issue #93 — the split loop is on by default. The
    /// `VOICE_SPLIT_WIRE_TASK` override is parsed trimmed and
    /// case-insensitive; an explicit falsy value is the kill switch, and
    /// anything unset or unrecognised falls back to the default.
    #[test]
    fn split_wire_task_is_on_by_default_and_falsy_env_turns_it_off() {
        assert!(select_split_wire(None, false), "unset env: the split loop");
        assert!(
            !select_split_wire(Some(false), true),
            "a falsy env is the kill switch"
        );
        assert!(select_split_wire(Some(true), false));
        for v in ["1", "true", "TRUE", " yes ", "On", "tRuE"] {
            assert_eq!(split_flag_override(Some(v)), Some(true), "{v:?}");
        }
        for v in ["0", "false", "FALSE", " no ", "Off"] {
            assert_eq!(split_flag_override(Some(v)), Some(false), "{v:?}");
        }
        for v in ["", "2", "maybe"] {
            assert_eq!(split_flag_override(Some(v)), None, "{v:?}");
        }
        assert_eq!(split_flag_override(None), None, "unset uses the default");
    }

    /// PURA-396 — the acceptance criterion: a single FIFO `mpsc<WireCmd>`
    /// orders audio teardown vs. voice-stop. A `WireSink::Split` issues
    /// each command in call order, so `clear_audio()` (drop buffered
    /// frames) lands before `voice_stop()` on the wire.
    #[test]
    fn wire_sink_split_preserves_command_fifo() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WireCmd>();
        {
            let mut wire = WireSink::Split(&tx);
            wire.clear_audio();
            wire.voice_stop();
            wire.chat_reply("hello".to_string());
            assert!(
                wire.channel_move(7).is_ok(),
                "a split channel_move never fails"
            );
        }
        assert!(matches!(rx.try_recv(), Ok(WireCmd::ClearAudio)));
        assert!(matches!(rx.try_recv(), Ok(WireCmd::VoiceStop)));
        assert!(matches!(rx.try_recv(), Ok(WireCmd::ChatReply(line)) if line == "hello"),);
        assert!(matches!(rx.try_recv(), Ok(WireCmd::ChannelMove(7))));
        assert!(rx.try_recv().is_err(), "exactly four commands issued");
    }

    /// After enqueue stamps the source URL as the title, a pipeline
    /// resolve `NowPlaying` must overwrite the queue-head title and
    /// re-emit `NowPlaying` / `QueueChanged` so SSE and REST see the
    /// resolved name (Contabo v1.6.2: watch URL stayed as the title).
    #[tokio::test]
    async fn resolve_title_updates_queue_head_and_reemits_now_playing() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let bot_id = BotId(1);
        let watch = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let enqueued = store
            .queue_enqueue(bot_id, NewTrack::url(watch, watch))
            .await
            .expect("enqueue watch URL");
        assert_eq!(enqueued.title, watch);

        let (events, mut rx) = broadcast::channel(16);
        apply_pipeline_now_playing(
            bot_id,
            &store,
            &events,
            "Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)".into(),
            watch.into(),
        )
        .await;

        let current = store
            .queue_current(bot_id)
            .await
            .unwrap()
            .expect("head still present");
        assert_eq!(
            current.title,
            "Rick Astley - Never Gonna Give You Up (Official Video) (4K Remaster)"
        );
        assert_eq!(current.id, enqueued.id, "track id is unchanged");
        assert_eq!(
            current.source,
            AudioSource::Url(watch.into()),
            "source URL is unchanged"
        );

        let mut saw_now_playing = None;
        let mut saw_queue_changed = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                BotEvent::NowPlaying(t) => saw_now_playing = Some(t),
                BotEvent::QueueChanged { current, len } => {
                    saw_queue_changed = Some((current, len));
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        let np = saw_now_playing.expect("must re-emit NowPlaying");
        assert_eq!(np.title, current.title);
        assert_eq!(np.id, enqueued.id);
        let (qc_current, qc_len) = saw_queue_changed.expect("must emit QueueChanged");
        assert_eq!(qc_len, 1);
        assert_eq!(qc_current.unwrap().title, current.title);
    }

    /// Direct Play has no queue head — keep the ephemeral id=0 Track so
    /// LivenessTracker / SSE still pick up the resolved title.
    #[tokio::test]
    async fn resolve_title_without_queue_emits_ephemeral_now_playing() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let (events, mut rx) = broadcast::channel(8);
        apply_pipeline_now_playing(
            BotId(1),
            &store,
            &events,
            "Resolved Title".into(),
            "https://www.youtube.com/watch?v=abc".into(),
        )
        .await;

        assert!(
            store.queue_current(BotId(1)).await.unwrap().is_none(),
            "empty queue stays empty"
        );
        let ev = rx.try_recv().expect("NowPlaying");
        match ev {
            BotEvent::NowPlaying(t) => {
                assert_eq!(t.id, TrackId(0));
                assert_eq!(t.title, "Resolved Title");
            }
            other => panic!("expected NowPlaying, got {other:?}"),
        }
    }

    /// Empty / whitespace titles must not clobber a URL placeholder.
    #[tokio::test]
    async fn empty_resolve_title_is_ignored() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let bot_id = BotId(1);
        store
            .queue_enqueue(
                bot_id,
                NewTrack::url("https://example.com/a", "https://example.com/a"),
            )
            .await
            .unwrap();
        let (events, mut rx) = broadcast::channel(8);
        apply_pipeline_now_playing(
            bot_id,
            &store,
            &events,
            "   ".into(),
            "https://example.com/a".into(),
        )
        .await;
        assert_eq!(
            store.queue_current(bot_id).await.unwrap().unwrap().title,
            "https://example.com/a"
        );
        assert!(rx.try_recv().is_err(), "no event on empty title");
    }

    /// A resolve title for a Play that is *not* the queued head must not
    /// overwrite the staged track — Play bypasses the queue.
    #[tokio::test]
    async fn resolve_title_does_not_clobber_unrelated_queue_head() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let bot_id = BotId(1);
        store
            .queue_enqueue(
                bot_id,
                NewTrack::url("queued", "https://example.com/queued.mp3"),
            )
            .await
            .unwrap();
        let (events, mut rx) = broadcast::channel(8);
        apply_pipeline_now_playing(
            bot_id,
            &store,
            &events,
            "Play title".into(),
            "https://www.youtube.com/watch?v=other".into(),
        )
        .await;
        assert_eq!(
            store.queue_current(bot_id).await.unwrap().unwrap().title,
            "queued"
        );
        match rx.try_recv().expect("ephemeral NowPlaying") {
            BotEvent::NowPlaying(t) => {
                assert_eq!(t.id, TrackId(0));
                assert_eq!(t.title, "Play title");
            }
            other => panic!("expected NowPlaying, got {other:?}"),
        }
    }

    /// PURA-396 — `install_pending_audio` hands a freshly-spawned
    /// pipeline's frame receiver to the wire task exactly once, bumping
    /// the pipeline-generation `epoch`; a second call with the receiver
    /// already taken is an epoch-stable no-op. The `epoch` is what lets
    /// the control task discard a teardown event from a replaced
    /// pipeline. Uses the `synthetic://` seam — no network / yt-dlp.
    #[tokio::test]
    async fn install_pending_audio_ships_receiver_once_and_bumps_epoch() {
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let bot_id = BotId(1);
        store
            .queue_enqueue(
                bot_id,
                NewTrack {
                    source: AudioSource::Url(
                        "synthetic://?hz=440&duration_ms=200&amplitude=0.5".into(),
                    ),
                    title: "tone".into(),
                    duration_secs: None,
                    requested_by: None,
                },
            )
            .await
            .expect("enqueue synthetic head");
        let (events, _rx) = broadcast::channel(64);
        let yt_cookie: Arc<RwLock<Option<PathBuf>>> = Arc::new(RwLock::new(None));
        let mut current_audio: Option<ActiveAudio> = None;
        auto_start_pending_track(
            &mut current_audio,
            &store,
            bot_id,
            &events,
            &yt_cookie,
            &VolumeHandle::default(),
        )
        .await;
        assert!(
            current_audio.as_ref().is_some_and(|a| a.audio_rx.is_some()),
            "a freshly-spawned pipeline carries an un-taken frame receiver",
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<WireCmd>();
        let mut epoch = 0u64;
        install_pending_audio(&mut current_audio, &mut epoch, &tx);
        assert_eq!(epoch, 1, "the first install bumps the generation epoch");
        assert!(
            matches!(rx.try_recv(), Ok(WireCmd::InstallAudio { epoch: 1, .. })),
            "the receiver is shipped to the wire task tagged with the epoch",
        );
        assert!(
            current_audio.as_ref().unwrap().audio_rx.is_none(),
            "the receiver was taken — the control task no longer drains frames",
        );

        // No fresh pipeline ⇒ the receiver is already gone ⇒ no-op.
        install_pending_audio(&mut current_audio, &mut epoch, &tx);
        assert_eq!(
            epoch, 1,
            "a second call with nothing pending is epoch-stable"
        );
        assert!(rx.try_recv().is_err(), "and ships no further WireCmd");
    }

    /// Chat gating end to end on the control side: the caller the wire
    /// side read off the book decides, and a policy written to the live
    /// cell (what `SetCommandPolicy` does) applies to the next line.
    #[tokio::test]
    async fn chat_control_follows_the_callers_groups_and_the_live_policy() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WireCmd>();
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let (events, _events_rx) = broadcast::channel(8);
        let yt_cookie: Arc<RwLock<Option<PathBuf>>> = Arc::new(RwLock::new(None));
        let yt_api_key: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        let volume = VolumeHandle::default();
        let mut current_audio: Option<ActiveAudio> = None;
        let policy = crate::perms::policy_cell(crate::ChatCommandPolicy::Registered);
        let guest = ChatLine {
            invoker: "guest".into(),
            invoker_id: 5,
            text: "!vol 10".into(),
            origin: ChatOrigin::Channel,
            caller: Some(Caller {
                server_groups: [8].into_iter().collect(),
                guest_group: 8,
            }),
        };
        let next_reply = |rx: &mut mpsc::UnboundedReceiver<WireCmd>| match rx.try_recv() {
            Ok(WireCmd::ChatReply(line)) => line,
            _ => panic!("expected a chat reply"),
        };

        let mut wire = WireSink::Split(&tx);
        dispatch_chat_line(
            &mut wire,
            &mut current_audio,
            BotId(3),
            "ts.example",
            &store,
            &events,
            &yt_cookie,
            &yt_api_key,
            &volume,
            &policy,
            &guest,
        )
        .await;
        let reply = next_reply(&mut rx);
        assert!(reply.starts_with("Refused !vol:"), "{reply}");
        assert_eq!(volume.get(), 1.0, "a refused !vol leaves the gain alone");

        set_policy(&policy, crate::ChatCommandPolicy::Everyone);
        dispatch_chat_line(
            &mut wire,
            &mut current_audio,
            BotId(3),
            "ts.example",
            &store,
            &events,
            &yt_cookie,
            &yt_api_key,
            &volume,
            &policy,
            &guest,
        )
        .await;
        assert_eq!(next_reply(&mut rx), "volume 10%");
        assert!((volume.get() - 0.1).abs() < 1e-6, "gain {}", volume.get());
    }

    /// Issue #93 — a direct Play over a live pipeline matches SkipNext:
    /// clear the wire receiver, then the end-of-voice packet, before the
    /// replacement is spawned. The first play has nothing to flush. Lead 0
    /// (the default) still builds no pacer; this is the jitter-buffer reset.
    #[tokio::test]
    async fn direct_play_over_active_audio_flushes_before_replacement() {
        let (tx, mut rx) = mpsc::unbounded_channel::<WireCmd>();
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let (events, _events_rx) = broadcast::channel(8);
        let yt_cookie: Arc<RwLock<Option<PathBuf>>> = Arc::new(RwLock::new(None));
        let volume = VolumeHandle::default();
        let mut current_audio: Option<ActiveAudio> = None;
        let source = AudioSource::Url("synthetic://?hz=440&duration_ms=200&amplitude=0".into());

        {
            let mut wire = WireSink::Split(&tx);
            handle_audio_command(
                &mut wire,
                AudioCommand::Play {
                    source: source.clone(),
                },
                &mut current_audio,
                BotId(7),
                &store,
                &events,
                &yt_cookie,
                &volume,
            )
            .await;
        }
        assert!(
            rx.try_recv().is_err(),
            "the first play has no previous receiver to clear",
        );
        assert!(current_audio.is_some(), "the first play spawned a pipeline");

        {
            let mut wire = WireSink::Split(&tx);
            handle_audio_command(
                &mut wire,
                AudioCommand::Play { source },
                &mut current_audio,
                BotId(7),
                &store,
                &events,
                &yt_cookie,
                &volume,
            )
            .await;
        }
        assert!(
            matches!(rx.try_recv(), Ok(WireCmd::ClearAudio)),
            "replacement drops the previous wire receiver first",
        );
        assert!(
            matches!(rx.try_recv(), Ok(WireCmd::VoiceStop)),
            "replacement sends the end-of-voice packet",
        );
        assert!(rx.try_recv().is_err(), "no further wire commands");
        assert!(current_audio.is_some(), "the replacement pipeline is live");
    }

    /// A bot that can never finish a handshake must still leave when
    /// `Shutdown` arrives during the connect/retry loop.
    ///
    /// Backoff is 30s and `max_attempts` stays `None` (unlimited — the
    /// same policy as production). The pre-fix actor sleeps that delay
    /// without reading the command channel, so the 3s bound fails there.
    #[tokio::test]
    async fn shutdown_during_connect_retry_exits_within_bound() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ts6-bot-shutdown-{nonce}"));
        std::fs::create_dir_all(&dir).expect("identity dir");
        let config = BotConfig::new("never-connects", dir.join("never.identity"))
            .with_server_addr("127.0.0.1:1")
            .with_auto_connect(true)
            .with_handshake_timeout(Duration::from_millis(200))
            .with_backoff(crate::BackoffConfig {
                initial: Duration::from_secs(30),
                max: Duration::from_secs(60),
                multiplier: 2.0,
                max_attempts: None,
            });
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let handle = crate::spawn_bot(
            BotId(7),
            config,
            store,
            Arc::new(RwLock::new(None)),
            Arc::new(RwLock::new(None)),
        );
        let bound = Duration::from_secs(3);
        let joined = tokio::time::timeout(bound, handle.shutdown()).await;
        let _ = std::fs::remove_dir_all(&dir);
        let joined = joined.unwrap_or_else(|_| {
            panic!("Shutdown during a connect that cannot succeed must exit within {bound:?}")
        });
        joined.expect("actor join");
    }

    /// Disconnect during the initial handshake must leave the bot
    /// `Disconnected`. The backoff counter is still zero at that point, so
    /// without a hold the startup auto-connect would immediately send the
    /// bot back to `Connecting`.
    #[tokio::test]
    async fn disconnect_during_initial_connect_stays_disconnected() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ts6-bot-disconnect-{nonce}"));
        std::fs::create_dir_all(&dir).expect("identity dir");
        let config = BotConfig::new("never-connects", dir.join("never.identity"))
            .with_server_addr("127.0.0.1:1")
            .with_auto_connect(true)
            .with_handshake_timeout(Duration::from_millis(200))
            .with_backoff(crate::BackoffConfig {
                initial: Duration::from_secs(30),
                max: Duration::from_secs(60),
                multiplier: 2.0,
                max_attempts: None,
            });
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let handle = crate::spawn_bot(
            BotId(8),
            config,
            store,
            Arc::new(RwLock::new(None)),
            Arc::new(RwLock::new(None)),
        );
        let mut events = handle.subscribe();
        handle
            .send(BotCommand::Disconnect)
            .await
            .expect("actor still running");
        let stopped = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match events.recv().await {
                    Ok(BotEvent::Disconnected { .. }) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        })
        .await;
        assert!(
            matches!(stopped, Ok(true)),
            "Disconnect during connect must reach Disconnected within 3s"
        );
        let reconnected = tokio::time::timeout(Duration::from_millis(400), async {
            loop {
                match events.recv().await {
                    Ok(BotEvent::StateChanged {
                        to: BotState::Connecting,
                        ..
                    }) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        })
        .await;
        assert!(
            !matches!(reconnected, Ok(true)),
            "explicit Disconnect must not be undone by the startup auto-connect"
        );
        let joined = tokio::time::timeout(Duration::from_secs(3), handle.shutdown()).await;
        let _ = std::fs::remove_dir_all(&dir);
        joined
            .expect("Shutdown after Disconnect must still exit")
            .expect("actor join");
    }

    /// Manual Disconnect of a bot that has already connected must stick.
    /// `backoff.reset()` on that connect leaves the attempt counter at
    /// zero, so without `hold_disconnected` the startup auto-connect
    /// sends the bot straight back to `Connecting`. An explicit Connect
    /// is what starts the next attempt.
    ///
    /// The connected loop is not driven here. A test-only waiter returns
    /// `ConnectedExit::Disconnect` when the command arrives, and the
    /// production `apply_connected_exit` arm runs.
    #[tokio::test(start_paused = true)]
    async fn disconnect_while_online_stays_disconnected() {
        let _guard = super::arm_scripted_online();
        let mut running = spawn_local_actor("online-disconnect", 9);
        assert!(
            wait_for(&mut running.events, Duration::from_secs(1), |ev| {
                matches!(ev, BotEvent::Connected { .. })
            })
            .await,
            "scripted handshake must report Connected"
        );
        running
            .tx
            .send(BotCommand::Disconnect)
            .await
            .expect("actor still running");
        assert!(
            wait_for(&mut running.events, Duration::from_secs(1), |ev| {
                matches!(
                    ev,
                    BotEvent::Disconnected {
                        kind: DisconnectKind::Clean,
                        ..
                    }
                )
            })
            .await,
            "manual Disconnect of an online bot must reach Disconnected"
        );
        // Long enough that an immediate auto-connect would already have
        // emitted `Connecting`. The actor is parked on the command
        // channel, so this sleep is pure logical time.
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(
            !running.saw_reconnect(),
            "online Disconnect must not be undone by auto-connect"
        );
        running
            .tx
            .send(BotCommand::Connect)
            .await
            .expect("actor still running");
        assert!(
            wait_for(&mut running.events, Duration::from_secs(1), |ev| {
                matches!(
                    ev,
                    BotEvent::StateChanged {
                        to: BotState::Connecting,
                        ..
                    }
                )
            })
            .await,
            "an explicit Connect is what starts the next attempt"
        );
        running.finish().await;
    }

    /// `Shutdown` sent only after the first failed handshake has entered
    /// `wait_backoff`. The handshake select is already done: the actor
    /// has published `BotEvent::Error` and is parked on the retry sleep.
    #[tokio::test(start_paused = true)]
    async fn shutdown_during_backoff_sleep_exits_without_waiting() {
        let mut running = spawn_local_actor("backoff-shutdown", 10);
        assert!(
            drive_to_retry_sleep(&mut running.events, Duration::from_millis(200)).await,
            "the first handshake must fail so the retry sleep begins"
        );
        let parked = tokio::time::Instant::now();
        running
            .tx
            .send(BotCommand::Shutdown)
            .await
            .expect("actor still running");
        running.finish().await;
        assert!(
            parked.elapsed() < Duration::from_secs(1),
            "Shutdown during wait_backoff must not wait out the 60s sleep, elapsed {:?}",
            parked.elapsed()
        );
    }

    /// `Disconnect` during the retry sleep stays `Disconnected` across a
    /// logical interval longer than the backoff.
    #[tokio::test(start_paused = true)]
    async fn disconnect_during_backoff_sleep_stays_disconnected() {
        let mut running = spawn_local_actor("backoff-disconnect", 11);
        assert!(
            drive_to_retry_sleep(&mut running.events, Duration::from_millis(200)).await,
            "the first handshake must fail so the retry sleep begins"
        );
        running
            .tx
            .send(BotCommand::Disconnect)
            .await
            .expect("actor still running");
        assert!(
            wait_for(&mut running.events, Duration::from_secs(1), |ev| {
                matches!(
                    ev,
                    BotEvent::Disconnected {
                        kind: DisconnectKind::Clean,
                        ..
                    }
                )
            })
            .await,
            "Disconnect during wait_backoff must reach Disconnected"
        );
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(
            !running.saw_reconnect(),
            "Disconnect during the retry sleep must not resume connecting"
        );
        running.finish().await;
    }

    struct LocalActor {
        tx: mpsc::Sender<BotCommand>,
        events: broadcast::Receiver<BotEvent>,
        join: tokio::task::JoinHandle<()>,
        _dir: TempDir,
    }

    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Actor on *this* runtime so `start_paused` governs its sleeps.
    /// `spawn_bot` would put it on the dedicated voice runtime, whose
    /// clock is not paused.
    fn spawn_local_actor(label: &str, id: u64) -> LocalActor {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ts6-bot-{label}-{nonce}"));
        std::fs::create_dir_all(&dir).expect("identity dir");
        let config = BotConfig::new(label, dir.join("never.identity"))
            .with_server_addr("127.0.0.1:1")
            .with_auto_connect(true)
            .with_handshake_timeout(Duration::from_millis(200))
            .with_backoff(crate::BackoffConfig {
                initial: Duration::from_secs(60),
                max: Duration::from_secs(60),
                multiplier: 2.0,
                max_attempts: None,
            });
        let (tx, rx) = mpsc::channel(8);
        let (events_tx, events_rx) = broadcast::channel(config.event_buffer.max(1));
        let store: Arc<dyn MusicBotStore> = Arc::new(InMemoryMusicBotStore::new());
        let join = tokio::spawn(super::run_bot(
            BotId(id),
            config,
            store,
            rx,
            events_tx,
            Arc::new(RwLock::new(None)),
            Arc::new(RwLock::new(None)),
            VolumeHandle::default(),
            crate::perms::policy_cell(crate::ChatCommandPolicy::Everyone),
        ));
        LocalActor {
            tx,
            events: events_rx,
            join,
            _dir: TempDir(dir),
        }
    }

    /// Advance logical time across handshake attempts until the actor
    /// publishes a connection `Error`, which it does immediately before
    /// parking in `wait_backoff`.
    async fn drive_to_retry_sleep(
        events: &mut broadcast::Receiver<BotEvent>,
        handshake: Duration,
    ) -> bool {
        for _ in 0..8 {
            tokio::task::yield_now().await;
            tokio::time::sleep(handshake).await;
            tokio::task::yield_now().await;
            loop {
                match events.try_recv() {
                    Ok(BotEvent::Error(_)) => return true,
                    Ok(_) => {}
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(broadcast::error::TryRecvError::Closed) => return false,
                }
            }
        }
        false
    }

    async fn wait_for(
        events: &mut broadcast::Receiver<BotEvent>,
        bound: Duration,
        mut pred: impl FnMut(&BotEvent) -> bool,
    ) -> bool {
        tokio::select! {
            biased;
            ok = async {
                loop {
                    match events.recv().await {
                        Ok(ev) if pred(&ev) => return true,
                        Ok(_) => {}
                        Err(_) => return false,
                    }
                }
            } => ok,
            _ = tokio::time::sleep(bound) => false,
        }
    }

    impl LocalActor {
        /// Events still sitting in this receiver. A fresh subscribe would
        /// miss them.
        fn saw_reconnect(&mut self) -> bool {
            loop {
                match self.events.try_recv() {
                    Ok(BotEvent::StateChanged {
                        to: BotState::Connecting,
                        ..
                    }) => return true,
                    Ok(BotEvent::Error(_)) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        }

        async fn finish(self) {
            drop(self.tx);
            tokio::select! {
                biased;
                res = self.join => res.expect("actor join"),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    panic!("actor did not exit within 1s of logical time");
                }
            }
        }
    }

    const FRAME_BYTES: &[u8] = b"opus-frame-1";

    #[derive(Clone, Debug)]
    enum WireStep {
        Enqueued,
        Flush { packets: usize, bytes: Vec<u8> },
        Events { wrote: usize, bytes: Vec<u8> },
    }

    struct ScriptedConn {
        queue: std::collections::VecDeque<Vec<u8>>,
        log: Arc<std::sync::Mutex<Vec<WireStep>>>,
    }

    impl ScriptedConn {
        fn drain_queue(&mut self) -> (usize, Vec<u8>) {
            let packets = self.queue.len();
            let mut bytes = Vec::new();
            while let Some(packet) = self.queue.pop_front() {
                bytes.extend(packet);
            }
            (packets, bytes)
        }
    }

    impl audio::OutgoingVoice for ScriptedConn {
        fn send_audio(
            &mut self,
            packet: tsproto_packets::packets::OutPacket,
        ) -> std::result::Result<(), tsclientlib::Error> {
            self.queue.push_back(packet.content().to_vec());
            self.push(WireStep::Enqueued);
            Ok(())
        }

        fn try_flush_outgoing(&mut self) -> std::result::Result<usize, tsclientlib::Error> {
            let (packets, bytes) = self.drain_queue();
            self.push(WireStep::Flush { packets, bytes });
            Ok(packets)
        }
    }

    impl ScriptedConn {
        fn push(&self, step: WireStep) {
            self.log
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(step);
        }
    }

    impl VoiceLoopConn for ScriptedConn {
        async fn next_event(
            &mut self,
        ) -> Option<std::result::Result<StreamItem, tsclientlib::Error>> {
            // Same moment `poll_send_acks` runs inside `events()`: a
            // packet still queued is written here, and only here, when
            // the direct flush did not take it.
            let (wrote, bytes) = self.drain_queue();
            self.push(WireStep::Events { wrote, bytes });
            std::future::pending().await
        }

        fn channel_move(&mut self, _target: ChannelId) -> Result<()> {
            Ok(())
        }

        fn chat_reply(&mut self, _line: &str) {}

        async fn shutdown(&mut self, _reason: &str) {}

        fn extract_chat(&self, _item: &StreamItem) -> Vec<ChatLine> {
            Vec::new()
        }

        fn handle_item(&mut self, _item: StreamItem) -> Option<ChannelId> {
            None
        }
    }

    fn contains_frame(bytes: &[u8]) -> bool {
        bytes
            .windows(FRAME_BYTES.len())
            .any(|window| window == FRAME_BYTES)
    }

    async fn drive_wire_frame(flush_on: bool) -> Vec<WireStep> {
        audio::set_inline_flush_override(Some(flush_on));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let conn = ScriptedConn {
            queue: std::collections::VecDeque::new(),
            log: Arc::clone(&log),
        };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (evt_tx, _evt_rx) = mpsc::unbounded_channel();
        let (events, _events_rx) = broadcast::channel(8);
        let (audio_tx, audio_rx) = mpsc::channel(4);
        let task = tokio::spawn(run_wire_loop(conn, cmd_rx, evt_tx, events));
        let now = std::time::Instant::now();
        cmd_tx
            .send(WireCmd::InstallAudio {
                rx: audio_rx,
                started_at: now,
                seek_base_secs: 0,
                epoch: 1,
            })
            .expect("command channel open");
        audio_tx
            .send(AudioMsg::Frame {
                bytes: bytes::Bytes::from_static(FRAME_BYTES),
                enqueued_at: now,
                scheduled_at: now,
            })
            .await
            .expect("audio channel open");

        let mut snapshot = Vec::new();
        for _ in 0..200 {
            snapshot = log
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if wire_log_ready(&snapshot, flush_on) {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(cmd_tx);
        task.await
            .expect("wire loop exits when the command channel closes");
        assert!(
            wire_log_ready(&snapshot, flush_on),
            "send loop did not reach the post-send events poll: {snapshot:?}"
        );
        snapshot
    }

    /// Issue #93 — installing audio while a receiver is already live sends
    /// the end-of-voice packet. The first install has nothing to reset, so
    /// a second install is exactly one voice-stop, not two.
    #[tokio::test]
    async fn install_audio_over_active_play_sends_one_voice_stop() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let conn = ScriptedConn {
            queue: std::collections::VecDeque::new(),
            log: Arc::clone(&log),
        };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (evt_tx, _evt_rx) = mpsc::unbounded_channel();
        let (events, _events_rx) = broadcast::channel(8);
        let task = tokio::spawn(run_wire_loop(conn, cmd_rx, evt_tx, events));
        let now = std::time::Instant::now();
        let (first_tx, first_rx) = mpsc::channel(1);
        let (second_tx, second_rx) = mpsc::channel(1);
        cmd_tx
            .send(WireCmd::InstallAudio {
                rx: first_rx,
                started_at: now,
                seek_base_secs: 0,
                epoch: 1,
            })
            .expect("command channel open");
        cmd_tx
            .send(WireCmd::InstallAudio {
                rx: second_rx,
                started_at: now,
                seek_base_secs: 0,
                epoch: 2,
            })
            .expect("command channel open");

        let enqueued = || {
            log.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .filter(|step| matches!(step, WireStep::Enqueued))
                .count()
        };
        let mut stops = enqueued();
        for _ in 0..200 {
            if stops >= 1 {
                break;
            }
            tokio::task::yield_now().await;
            stops = enqueued();
        }
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        stops = enqueued();
        let snapshot = log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        drop(first_tx);
        drop(second_tx);
        drop(cmd_tx);
        task.await.expect("wire loop exits");
        assert_eq!(
            stops, 1,
            "replacing an installed play sends one end-of-voice packet: {snapshot:?}"
        );
    }

    fn wire_log_ready(log: &[WireStep], flush_on: bool) -> bool {
        let Some(send_at) = log
            .iter()
            .position(|step| matches!(step, WireStep::Enqueued))
        else {
            return false;
        };
        let after = &log[send_at + 1..];
        if flush_on {
            let flush_at = after
                .iter()
                .position(|step| matches!(step, WireStep::Flush { packets: 1.., .. }));
            let events_at = after
                .iter()
                .position(|step| matches!(step, WireStep::Events { .. }));
            matches!((flush_at, events_at), (Some(flush), Some(events)) if flush < events)
        } else {
            !log.iter()
                .any(|step| matches!(step, WireStep::Flush { .. }))
                && after
                    .iter()
                    .any(|step| matches!(step, WireStep::Events { wrote: 1.., .. }))
        }
    }

    fn assert_flush_off(log: &[WireStep]) {
        assert!(
            !log.iter()
                .any(|step| matches!(step, WireStep::Flush { .. })),
            "flag off does not call the direct flush: {log:?}"
        );
        let send_at = log
            .iter()
            .position(|step| matches!(step, WireStep::Enqueued))
            .expect("one send_audio");
        assert_eq!(
            log.iter()
                .filter(|step| matches!(step, WireStep::Enqueued))
                .count(),
            1,
            "one enqueue, same as the pre-flag send loop: {log:?}"
        );
        assert!(
            log.iter()
                .take(send_at)
                .all(|step| !matches!(step, WireStep::Events { wrote: 1.., .. })),
            "nothing is written before send_audio: {log:?}"
        );
        match log
            .iter()
            .skip(send_at + 1)
            .find(|step| matches!(step, WireStep::Events { wrote: 1.., .. }))
        {
            Some(WireStep::Events {
                wrote: 1, bytes, ..
            }) => {
                assert!(
                    contains_frame(bytes),
                    "the events poll writes the packet that send_audio only enqueued"
                );
            }
            other => panic!(
                "flag off writes the packet on the next events poll, got {other:?} in {log:?}"
            ),
        }
    }

    fn assert_flush_on(log: &[WireStep]) {
        let send_at = log
            .iter()
            .position(|step| matches!(step, WireStep::Enqueued))
            .expect("one send_audio");
        let after = &log[send_at + 1..];
        let flush_at = after
            .iter()
            .position(|step| matches!(step, WireStep::Flush { packets: 1.., .. }))
            .expect("direct flush");
        let events_at = after
            .iter()
            .position(|step| matches!(step, WireStep::Events { .. }))
            .expect("events poll");
        assert!(
            flush_at < events_at,
            "the flush writes the packet before the next events poll: {log:?}"
        );
        match &after[flush_at] {
            WireStep::Flush {
                packets: 1, bytes, ..
            } => {
                assert!(
                    contains_frame(bytes),
                    "the direct flush writes the enqueued voice packet"
                );
            }
            other => panic!("expected one flushed packet, got {other:?}"),
        }
        match &after[events_at] {
            WireStep::Events { wrote: 0, .. } => {}
            other => {
                panic!("the events poll must not write a packet the flush already wrote: {other:?}")
            }
        }
    }
}
