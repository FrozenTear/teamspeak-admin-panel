//! Bot supervisor — PURA-118 WS-1.
//!
//! Spawns + tracks N bot actors. The supervisor doesn't own the
//! configuration of any individual bot; it just hands handles back to the
//! caller. WS-3+ may grow it (per-bot persistence, restart policy, etc).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use music_bot_audio::VolumeHandle;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::bot::run_bot;
use crate::command::BotCommand;
use crate::config::{BotConfig, BotId};
use crate::event::BotEvent;
use crate::perms::{PolicyCell, policy_cell};
use crate::store::{
    InMemoryMusicBotStore, LibraryEntry, LibraryEntryId, MusicBotStore, NewLibraryEntry,
    PlaylistName, StoreResult, Track,
};
use crate::summon::SummonDirector;

/// Capacity of each bot's command queue. The dispatcher only ever has
/// one in-flight command, but a small buffer absorbs UI jitter without
/// blocking the supervisor.
const COMMAND_BUFFER: usize = 16;

/// Spawn a bot actor without a supervisor. The caller owns the returned
/// `BotHandle` directly. The supervisor builds its bots the same way,
/// with one difference: a supervised bot plays through its server's
/// shared output-gain cell (see [`BotSupervisor::spawn`]), and a bot
/// spawned here has a gain of its own.
///
/// `store` is the `MusicBotStore` the actor uses for queue / playlist /
/// library state — see [`InMemoryMusicBotStore`] for a default; WS-5
/// will ship the SurrealDB-backed impl in `ts6-manager-server`.
///
/// `yt_cookie` is the live-updated cookie-file path (PURA-223). The bot
/// actor reads it at track-play time so UI uploads take effect without a
/// manager restart. Pass `Arc::new(RwLock::new(None))` to disable cookies.
///
/// PURA-367 — the actor runs on the dedicated [`crate::runtime`] voice
/// runtime, not the caller's runtime, so its 20 ms audio-frame cadence is
/// isolated from web/DB scheduler latency. The returned `JoinHandle` is
/// still awaitable from the caller's runtime (tokio handles are
/// runtime-agnostic), and the `BotCommand` / `BotEvent` channels cross
/// the runtime boundary unchanged.
pub fn spawn_bot(
    id: BotId,
    config: BotConfig,
    store: Arc<dyn MusicBotStore>,
    yt_cookie: Arc<RwLock<Option<PathBuf>>>,
    yt_api_key: Arc<RwLock<Option<String>>>,
) -> BotHandle {
    spawn_bot_with(id, config, store, yt_cookie, yt_api_key, None)
}

/// [`spawn_bot`] for a bot that belongs to a supervisor. With `summon`
/// the bot's output gain is that director's cell for the bot's server,
/// registered here before the actor is spawned, so the summon clients on
/// that server play at the same gain from the moment this returns.
/// Without one the bot keeps a handle of its own.
fn spawn_bot_with(
    id: BotId,
    config: BotConfig,
    store: Arc<dyn MusicBotStore>,
    yt_cookie: Arc<RwLock<Option<PathBuf>>>,
    yt_api_key: Arc<RwLock<Option<String>>>,
    summon: Option<&SummonDirector>,
) -> BotHandle {
    let bot_volume = match summon {
        Some(director) => director.server_volume(&config.server_addr),
        None => VolumeHandle::default(),
    };
    #[cfg(test)]
    let volume = bot_volume.clone();
    // The live chat-command policy. The handle writes it on
    // `SetCommandPolicy`; the actor reads it per chat line, and the
    // director reads it for this server's summon clients.
    let policy = policy_cell(config.command_policy.clone());
    if let Some(director) = summon {
        director.register_policy(&config.server_addr, id.0, policy.clone());
    }
    let policy_for_actor = policy.clone();
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_BUFFER);
    let (event_tx, _) = broadcast::channel(config.event_buffer.max(1));
    let event_tx_for_actor = event_tx.clone();
    let cfg_for_actor = config.clone();
    let store_for_actor = Arc::clone(&store);
    let join = crate::runtime::voice_runtime().spawn(async move {
        run_bot(
            id,
            cfg_for_actor,
            store_for_actor,
            cmd_rx,
            event_tx_for_actor,
            yt_cookie,
            yt_api_key,
            bot_volume,
            policy_for_actor,
        )
        .await;
    });
    BotHandle {
        id,
        config,
        policy,
        commands: cmd_tx,
        events: event_tx,
        join,
        #[cfg(test)]
        volume,
    }
}

/// Caller-facing handle for one bot. Holds the command sender, an event
/// receiver factory, and a join handle so callers can decide between
/// `await`-ing termination or detaching.
pub struct BotHandle {
    id: BotId,
    config: BotConfig,
    /// Live chat-command policy, shared with the actor and the director.
    policy: PolicyCell,
    commands: mpsc::Sender<BotCommand>,
    events: broadcast::Sender<BotEvent>,
    join: JoinHandle<()>,
    /// A clone of the output-gain handle the actor plays through, so a
    /// test can see which cell the actor got.
    #[cfg(test)]
    volume: VolumeHandle,
}

impl BotHandle {
    pub fn id(&self) -> BotId {
        self.id
    }

    pub fn config(&self) -> &BotConfig {
        &self.config
    }

    /// Dispatch a command. Returns `Err` only if the actor task has
    /// already exited (channel closed); the actor itself never rejects
    /// commands by closing the channel — it emits `BotEvent::Error`
    /// instead.
    pub async fn send(&self, cmd: BotCommand) -> Result<(), SendError> {
        let Some(cmd) = self.apply_locally(cmd)? else {
            return Ok(());
        };
        self.commands
            .send(cmd)
            .await
            .map_err(|_| SendError::ActorGone)
    }

    /// Try to dispatch without awaiting capacity.
    pub fn try_send(&self, cmd: BotCommand) -> Result<(), SendError> {
        let Some(cmd) = self.apply_locally(cmd)? else {
            return Ok(());
        };
        self.commands.try_send(cmd).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => SendError::Full,
            mpsc::error::TrySendError::Closed(_) => SendError::ActorGone,
        })
    }

    /// The chat-command policy in force now.
    pub fn command_policy(&self) -> crate::ChatCommandPolicy {
        crate::perms::read_policy(&self.policy)
    }

    /// Commands the handle answers itself. `SetCommandPolicy` writes the
    /// live cell: it is valid in every lifecycle state, so it must not
    /// wait behind (or be rejected by) the actor's state machine. Returns
    /// the command when the actor should get it.
    fn apply_locally(&self, cmd: BotCommand) -> Result<Option<BotCommand>, SendError> {
        match cmd {
            BotCommand::SetCommandPolicy(policy) => {
                if self.commands.is_closed() {
                    return Err(SendError::ActorGone);
                }
                // The panel validates before sending; a value that does
                // not normalize (group 0) is harmless and kept as sent.
                let policy = policy.clone().normalized().unwrap_or(policy);
                info!(bot = %self.id, ?policy, "chat command policy set");
                *self.policy.write().unwrap_or_else(|err| err.into_inner()) = policy;
                Ok(None)
            }
            other => Ok(Some(other)),
        }
    }

    /// Subscribe to this bot's event stream. Receivers are independent —
    /// each call returns a fresh receiver positioned at the next event.
    pub fn subscribe(&self) -> broadcast::Receiver<BotEvent> {
        self.events.subscribe()
    }

    /// Convenience: send `Shutdown` and await the actor task.
    pub async fn shutdown(self) -> Result<(), SendError> {
        // Best-effort send; the actor may already be exiting.
        let _ = self.commands.send(BotCommand::Shutdown).await;
        // Drop the sender so the actor's `rx.recv()` resolves to `None`
        // after the Shutdown is processed (matters when `auto_connect`
        // was off and we never went online).
        drop(self.commands);
        self.join.await.map_err(|err| {
            crate::voice_bug_report::record_actor_panic(format!("{err:?}"));
            warn!(?err, "bot actor panicked on shutdown");
            SendError::ActorGone
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("bot actor has exited")]
    ActorGone,
    #[error("bot command queue is full")]
    Full,
}

/// The supervisor holds the canonical map of live bots so the rest of
/// the app (REST, FE, chat-bridge) can look up by `BotId` without
/// re-plumbing each handle.
pub struct BotSupervisor {
    next_id: AtomicU64,
    bots: Arc<Mutex<HashMap<BotId, BotHandle>>>,
    store: Arc<dyn MusicBotStore>,
    summon: SummonDirector,
}

impl Default for BotSupervisor {
    /// Default supervisor uses an in-memory store. Production wiring
    /// (`ts6-manager-server` in WS-5) will pass a SurrealDB-backed
    /// store via [`BotSupervisor::with_store`].
    fn default() -> Self {
        Self::with_store(Arc::new(InMemoryMusicBotStore::new()))
    }
}

impl BotSupervisor {
    /// Convenience — `BotSupervisor::default()` plus a fresh in-memory
    /// store. Used by tests + the WS-1 prototype where persistence
    /// across process restarts isn't a requirement.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a supervisor backed by the supplied store. WS-5 wires the
    /// SurrealDB impl in here.
    pub fn with_store(store: Arc<dyn MusicBotStore>) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            bots: Arc::new(Mutex::new(HashMap::new())),
            store,
            summon: SummonDirector::new(std::env::temp_dir().join("ts6-quiet-identities")),
        }
    }

    /// Temporary summon clients. Not part of [`Self::list`].
    pub fn summon(&self) -> &SummonDirector {
        &self.summon
    }

    /// A saved-bot push. `cap` is the number this push carries. `None`
    /// does not arm summon.
    pub fn note_summon_push(
        &self,
        server: &str,
        bot_id: u64,
        cap: Option<u32>,
        saved_identity: &std::path::Path,
    ) {
        self.summon.note_push(server, bot_id, cap, saved_identity);
    }

    /// The music process accepts a new cap for one server.
    pub fn accept_summon_cap(&self, server: &str, cap: u32) -> Result<(), String> {
        self.summon.accept_cap(server, cap)
    }

    /// Put the process back on the cap the database still has. `None`
    /// clears the number, so no new summon starts on that server.
    pub fn restore_summon_cap(&self, server: &str, cap: Option<u32>) -> Result<(), String> {
        self.summon.restore_cap(server, cap)
    }

    /// The channel summon clients on one server wait in. `None` means
    /// none is picked: a summon client that is done disconnects.
    pub fn set_summon_home(&self, server: &str, home: Option<u64>) -> Result<(), String> {
        self.summon.set_home(server, home)
    }

    /// Open real TeamSpeak sessions for summon clients. Saved-bot connect
    /// and disconnect do not call this, and do not start or stop summon
    /// clients.
    pub fn enable_quiet_sessions(
        &self,
        identity_dir: std::path::PathBuf,
        yt_cookie: Arc<RwLock<Option<std::path::PathBuf>>>,
        yt_api_key: Arc<RwLock<Option<String>>>,
    ) {
        self.summon.enable_live(identity_dir, yt_cookie, yt_api_key);
    }

    /// Borrow the store. Tests + WS-5 REST handlers reach for this when
    /// they need to mutate playlist/library state outside the bot's
    /// command dispatch.
    pub fn store(&self) -> &Arc<dyn MusicBotStore> {
        &self.store
    }

    /// Spawn a fresh bot actor. The returned id is also looked up via
    /// `get` / `list`; the handle is what the caller drives directly.
    /// We intentionally hand the same handle to both the supervisor map
    /// and the caller — the supervisor map keeps the actor alive past
    /// the caller dropping its copy, which is what callers want when
    /// the bot is owned by the long-lived service rather than a
    /// request handler.
    ///
    /// `yt_cookie` is the live-updated cookie-file path (PURA-223).
    /// The caller typically passes `AppState::yt_cookie.clone()`.
    ///
    /// The bot plays through its server's output-gain cell on
    /// [`Self::summon`], registered before this returns. The other saved
    /// bots and the summon clients on that server share it.
    pub async fn spawn(
        &self,
        config: BotConfig,
        yt_cookie: Arc<RwLock<Option<PathBuf>>>,
        yt_api_key: Arc<RwLock<Option<String>>>,
    ) -> BotId {
        let id = BotId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let name = config.name.clone();
        let handle = spawn_bot_with(
            id,
            config,
            Arc::clone(&self.store),
            yt_cookie,
            yt_api_key,
            Some(&self.summon),
        );
        self.bots.lock().await.insert(id, handle);
        info!(%id, %name, "spawned bot");
        id
    }

    /// Spawn a bot under a caller-chosen `id` instead of a freshly-minted
    /// one. Used by the manager's boot-time rehydration path (PURA-357):
    /// persisted bots are re-spawned under their original ids so REST /
    /// FE references survive a process restart or image upgrade.
    ///
    /// The monotonic id counter is bumped past `id` so a subsequent
    /// [`spawn`](Self::spawn) cannot mint a colliding id, regardless of
    /// the order rehydrated ids arrive in.
    pub async fn spawn_with_id(
        &self,
        id: BotId,
        config: BotConfig,
        yt_cookie: Arc<RwLock<Option<PathBuf>>>,
        yt_api_key: Arc<RwLock<Option<String>>>,
    ) -> BotId {
        let name = config.name.clone();
        let handle = spawn_bot_with(
            id,
            config,
            Arc::clone(&self.store),
            yt_cookie,
            yt_api_key,
            Some(&self.summon),
        );
        self.bots.lock().await.insert(id, handle);
        // Keep the minted-id counter ahead of every rehydrated id.
        self.next_id.fetch_max(id.0 + 1, Ordering::Relaxed);
        info!(%id, %name, "rehydrated bot");
        id
    }

    /// Send a command to a tracked bot.
    pub async fn send(&self, id: BotId, cmd: BotCommand) -> Result<(), SendError> {
        let bots = self.bots.lock().await;
        let handle = bots.get(&id).ok_or(SendError::ActorGone)?;
        handle.send(cmd).await
    }

    /// Subscribe to a tracked bot's events.
    pub async fn subscribe(&self, id: BotId) -> Option<broadcast::Receiver<BotEvent>> {
        self.bots.lock().await.get(&id).map(|h| h.subscribe())
    }

    /// Best-effort hint at the next minted id (max live id + 1).
    pub async fn next_id_hint(&self) -> u64 {
        self.list().await.iter().map(|i| i.id.0).max().unwrap_or(0) + 1
    }

    /// Snapshot of currently tracked bot IDs + their configs. Cheap so
    /// REST handlers can call it on every request.
    pub async fn list(&self) -> Vec<BotInfo> {
        self.bots
            .lock()
            .await
            .values()
            .map(|h| BotInfo {
                id: h.id,
                name: h.config.name.clone(),
                server_addr: h.config.server_addr.clone(),
            })
            .collect()
    }

    /// Tear a single bot down. Returns once the actor task has exited.
    pub async fn shutdown_bot(&self, id: BotId) -> Result<(), SendError> {
        let handle = self.bots.lock().await.remove(&id);
        match handle {
            Some(h) => {
                let server = h.config.server_addr.clone();
                let result = h.shutdown().await;
                self.summon.forget_saved(&server, id.0);
                result
            }
            None => Err(SendError::ActorGone),
        }
    }

    // -----------------------------------------------------------------
    // PURA-121 WS-3 — playlist + library CRUD.
    //
    // These don't go through `BotCommand` because they aren't lifecycle
    // ops — REST + chat surfaces shouldn't have to round-trip through
    // the actor's mpsc to add a playlist entry. Each method also emits
    // a `BotEvent` on the bot's broadcast channel so subscribers can
    // refetch without polling.
    // -----------------------------------------------------------------

    pub async fn playlist_create(&self, bot: BotId, name: PlaylistName) -> StoreResult<()> {
        self.store.playlist_create(bot, name.clone()).await?;
        self.notify(bot, BotEvent::PlaylistChanged(name)).await;
        Ok(())
    }

    pub async fn playlist_rename(
        &self,
        bot: BotId,
        old: PlaylistName,
        new: PlaylistName,
    ) -> StoreResult<()> {
        self.store.playlist_rename(bot, old, new.clone()).await?;
        self.notify(bot, BotEvent::PlaylistChanged(new)).await;
        Ok(())
    }

    pub async fn playlist_delete(&self, bot: BotId, name: PlaylistName) -> StoreResult<()> {
        self.store.playlist_delete(bot, name.clone()).await?;
        self.notify(bot, BotEvent::PlaylistChanged(name)).await;
        Ok(())
    }

    pub async fn playlist_add_track(
        &self,
        bot: BotId,
        name: &PlaylistName,
        track: crate::store::NewTrack,
    ) -> StoreResult<Track> {
        let stored = self.store.playlist_add_track(bot, name, track).await?;
        self.notify(bot, BotEvent::PlaylistChanged(name.clone()))
            .await;
        Ok(stored)
    }

    pub async fn playlist_remove_track(
        &self,
        bot: BotId,
        name: &PlaylistName,
        id: crate::store::TrackId,
    ) -> StoreResult<bool> {
        let changed = self.store.playlist_remove_track(bot, name, id).await?;
        if changed {
            self.notify(bot, BotEvent::PlaylistChanged(name.clone()))
                .await;
        }
        Ok(changed)
    }

    pub async fn playlist_list(&self, bot: BotId) -> StoreResult<Vec<PlaylistName>> {
        self.store.playlist_list(bot).await
    }

    pub async fn playlist_list_tracks(
        &self,
        bot: BotId,
        name: &PlaylistName,
    ) -> StoreResult<Vec<Track>> {
        self.store.playlist_list_tracks(bot, name).await
    }

    pub async fn library_add(
        &self,
        bot: BotId,
        entry: NewLibraryEntry,
    ) -> StoreResult<LibraryEntry> {
        let stored = self.store.library_add(bot, entry).await?;
        self.notify(bot, BotEvent::LibraryChanged).await;
        Ok(stored)
    }

    pub async fn library_remove(&self, bot: BotId, id: LibraryEntryId) -> StoreResult<bool> {
        let removed = self.store.library_remove(bot, id).await?;
        if removed {
            self.notify(bot, BotEvent::LibraryChanged).await;
        }
        Ok(removed)
    }

    pub async fn library_lookup(
        &self,
        bot: BotId,
        id: LibraryEntryId,
    ) -> StoreResult<Option<LibraryEntry>> {
        self.store.library_lookup(bot, id).await
    }

    pub async fn library_list(
        &self,
        bot: BotId,
        tag: Option<&str>,
    ) -> StoreResult<Vec<LibraryEntry>> {
        self.store.library_list(bot, tag).await
    }

    /// Best-effort emit on a tracked bot's broadcast channel. If the bot
    /// isn't tracked (already shut down) we drop the event silently —
    /// every WS-3 caller is OK with that since the persisted state is
    /// authoritative for late-coming subscribers.
    async fn notify(&self, bot: BotId, event: BotEvent) {
        if let Some(handle) = self.bots.lock().await.get(&bot) {
            let _ = handle.events.send(event);
        }
    }

    /// Tear every tracked bot and every summon client down for a graceful
    /// exit: each sends a proper TeamSpeak disconnect. All of them at
    /// once, each bounded by `per_client`, so the whole call takes about
    /// `per_client` however many clients there are. A client that runs
    /// out of time is left to the process exit (the server then sees it
    /// time out, as before).
    ///
    /// Summon clients stop starting from the moment this is called.
    pub async fn shutdown_all(&self, per_client: Duration) -> ShutdownSummary {
        let handles: Vec<BotHandle> = {
            let mut map = self.bots.lock().await;
            map.drain().map(|(_, h)| h).collect()
        };
        let bots = handles.len();
        let bot_stops = futures::future::join_all(handles.into_iter().map(|handle| async move {
            let id = handle.id();
            match tokio::time::timeout(per_client, handle.shutdown()).await {
                Ok(Ok(())) => true,
                Ok(Err(err)) => {
                    warn!(%id, ?err, "bot shutdown failed");
                    false
                }
                Err(_) => {
                    warn!(%id, ?per_client, "bot did not disconnect in time");
                    false
                }
            }
        }));
        let (bot_results, summons) = tokio::join!(bot_stops, self.summon.shutdown(per_client));
        let summary = ShutdownSummary {
            bots,
            bots_clean: bot_results.into_iter().filter(|ok| *ok).count(),
            summons: summons.total,
            summons_clean: summons.clean,
        };
        info!(?summary, "music clients shut down");
        summary
    }
}

/// What [`BotSupervisor::shutdown_all`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShutdownSummary {
    /// Saved bots that were running.
    pub bots: usize,
    /// Saved bots whose actor finished (disconnect sent) within the timeout.
    pub bots_clean: usize,
    /// Summon client sessions that were running.
    pub summons: usize,
    /// Summon sessions that ended within the timeout.
    pub summons_clean: usize,
}

/// Lightweight read-only view used by `BotSupervisor::list`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BotInfo {
    pub id: BotId,
    pub name: String,
    pub server_addr: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_config(name: &str) -> BotConfig {
        // `auto_connect = false` keeps the spawned actor in `Disconnected`
        // so the test never touches the network.
        BotConfig::new(name, std::env::temp_dir().join(format!("{name}.identity")))
            .with_auto_connect(false)
    }

    /// Graceful exit: every bot is shut down, all at once, and the map is
    /// empty afterwards.
    #[tokio::test]
    async fn shutdown_all_stops_every_bot_in_parallel() {
        let sup = BotSupervisor::new();
        let cookie = Arc::new(RwLock::new(None));
        let api_key = Arc::new(RwLock::new(None));
        for n in 0..4 {
            sup.spawn(
                idle_config(&format!("shutdown-all-{n}")),
                Arc::clone(&cookie),
                Arc::clone(&api_key),
            )
            .await;
        }
        let summary = sup.shutdown_all(Duration::from_secs(3)).await;
        assert_eq!(
            summary,
            ShutdownSummary {
                bots: 4,
                bots_clean: 4,
                summons: 0,
                summons_clean: 0,
            }
        );
        assert!(sup.list().await.is_empty());
        assert!(sup.summon().is_closing_for_tests());
    }

    /// `SetCommandPolicy` lands in the live cell from any lifecycle state
    /// (this bot never connects), reaches the server's summon gate, and
    /// a shut-down bot no longer counts there.
    #[tokio::test]
    async fn set_command_policy_updates_the_bot_and_the_summon_gate() {
        use crate::ChatCommandPolicy;
        use crate::perms::{Caller, Denial};

        let sup = BotSupervisor::new();
        let cookie = Arc::new(RwLock::new(None));
        let api_key = Arc::new(RwLock::new(None));
        let config = idle_config("gated")
            .with_server_addr("Gate.Example")
            .with_command_policy(ChatCommandPolicy::Groups {
                server_group_ids: vec![6],
            });
        let id = sup.spawn(config, cookie, api_key).await;
        let member = Caller {
            server_groups: [12].into_iter().collect(),
            guest_group: 8,
        };
        // The summon gate reads the spawn-time policy, keyed by the
        // canonical address.
        assert_eq!(
            sup.summon()
                .summon_access("gate.example:9987", Some(&member)),
            Err(Denial::NotInGroups { allowed: vec![6] })
        );

        sup.send(
            id,
            BotCommand::SetCommandPolicy(ChatCommandPolicy::Groups {
                server_group_ids: vec![12, 12],
            }),
        )
        .await
        .expect("set policy");
        let bots = sup.bots.lock().await;
        assert_eq!(
            bots.get(&id).unwrap().command_policy(),
            ChatCommandPolicy::Groups {
                server_group_ids: vec![12]
            },
            "stored normalized"
        );
        drop(bots);
        assert_eq!(
            sup.summon().summon_access("gate.example", Some(&member)),
            Ok(())
        );

        sup.shutdown_bot(id).await.expect("shutdown");
        // No saved bot left: the default policy, not the removed bot's.
        assert_eq!(
            sup.summon().summon_access("gate.example", Some(&member)),
            crate::perms::may_control(&crate::DEFAULT_CHAT_COMMAND_POLICY, Some(&member))
        );
    }

    /// PURA-357 — a rehydrated bot keeps its persisted id, and a bot
    /// spawned afterwards must not collide with it even though the
    /// rehydrated id is higher than the supervisor's fresh counter.
    #[tokio::test]
    async fn spawn_with_id_preserves_id_and_advances_the_counter() {
        let sup = BotSupervisor::new();
        let cookie = Arc::new(RwLock::new(None));
        let api_key = Arc::new(RwLock::new(None));

        let rehydrated = sup
            .spawn_with_id(
                BotId(5),
                idle_config("rehydrated"),
                Arc::clone(&cookie),
                Arc::clone(&api_key),
            )
            .await;
        assert_eq!(rehydrated, BotId(5), "rehydration must keep the stored id");

        // A fresh spawn must land past every rehydrated id, not at 1.
        let fresh = sup
            .spawn(
                idle_config("fresh"),
                Arc::clone(&cookie),
                Arc::clone(&api_key),
            )
            .await;
        assert_eq!(fresh, BotId(6), "fresh spawn must not collide with id 5");

        let ids: Vec<u64> = {
            let mut v: Vec<u64> = sup.list().await.into_iter().map(|i| i.id.0).collect();
            v.sort_unstable();
            v
        };
        assert_eq!(ids, vec![5, 6]);

        sup.shutdown_all(Duration::from_secs(3)).await;
    }

    /// A bot the supervisor starts registers its output gain on the
    /// supervisor's director, under the server it dials, before `spawn`
    /// returns. A second bot on the same server plays through that same
    /// cell at the gain in force. Summon clients on that server take the
    /// same handle. Nothing has to enable live summon sessions first.
    #[tokio::test]
    async fn a_supervised_bot_registers_its_volume_for_its_server() {
        let sup = BotSupervisor::new();
        let cookie = Arc::new(RwLock::new(None));
        let api_key = Arc::new(RwLock::new(None));
        assert!(sup.summon().volume_for("vol.example").is_none());

        let first = sup
            .spawn(
                idle_config("vol-first").with_server_addr("Vol.Example:9987"),
                Arc::clone(&cookie),
                Arc::clone(&api_key),
            )
            .await;
        // Registered by the time `spawn` returns. No wait on the actor.
        let registered = sup
            .summon()
            .volume_for("vol.example")
            .expect("the bot did not register its volume");
        assert_eq!(registered.get(), music_bot_audio::UNITY_GAIN);
        let first_volume = sup.bots.lock().await[&first].volume.clone();
        registered.set(0.5);
        assert_eq!(first_volume.get(), 0.5, "the actor has another cell");

        // A second bot on the server, in another spelling, takes the
        // cell in force and its gain. It does not reset it to unity.
        let second = sup
            .spawn(
                idle_config("vol-second").with_server_addr("vol.example"),
                Arc::clone(&cookie),
                Arc::clone(&api_key),
            )
            .await;
        let second_volume = sup.bots.lock().await[&second].volume.clone();
        assert_eq!(second_volume.get(), 0.5);
        second_volume.set(0.3);
        assert_eq!(first_volume.get(), 0.3);
        assert_eq!(registered.get(), 0.3);

        // Another server, or another port on this one, is a separate cell.
        assert!(sup.summon().volume_for("elsewhere.example").is_none());
        assert!(sup.summon().volume_for("vol.example:9988").is_none());

        sup.shutdown_all(Duration::from_secs(3)).await;
    }
}
