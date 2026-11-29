//! Music-bot product crate — PURA-117 / PURA-118 WS-1.
//!
//! Owns the **bot lifecycle skeleton** for the broader voice bots track.
//! No audio dispatch yet — WS-2 plugs the yt-dlp / FFmpeg / Opus pipeline
//! into `BotCommand::Audio(...)` here, WS-3 layers the queue / playlist /
//! library on top, WS-4 bridges TS6 chat into commands, WS-5 surfaces
//! REST endpoints, and WS-6 wires the FE-PAGES Dioxus UI.
//!
//! See `docs/voice/music-bot-lifecycle.md` for the state diagram and
//! command/event tables (renormalised every WS).

mod audio;
mod backoff;
mod bot;
mod chat;
mod command;
mod config;
mod event;
pub mod healthcheck;
mod perms;
mod quiet_session;
mod runtime;
pub mod runtime_api;
pub mod runtime_http;
mod state;
mod store;
mod summon;
mod supervisor;
mod voice_bug_report;

pub use backoff::{BackoffConfig, ExponentialBackoff, Refusal};
pub use chat::{ParseError as ChatParseError, ParsedCommand, parse as parse_chat_command};
pub use command::{AudioCommand, AudioSource, BotCommand, ChannelId, QueueCommand};
pub use config::{BotConfig, BotId};
pub use event::{BotError, BotEvent, DisconnectKind};
pub use perms::{ChatCommandPolicy, DEFAULT_CHAT_COMMAND_POLICY};
pub use runtime::ensure_voice_runtime;
pub use state::{BotState, IllegalTransition};
pub use store::{
    InMemoryMusicBotStore, LibraryEntry, LibraryEntryId, MusicBotStore, NewLibraryEntry, NewTrack,
    PlaylistName, SNAPSHOT_VERSION, StoreError, StoreResult, Track, TrackId,
};
pub use summon::{
    Heard, MAX_SUMMON_CAP, MIN_PARALLEL_SUMMONS, SummonDirector, SummonShutdown, canon_server_addr,
    parallel_limit,
};
pub use supervisor::{BotHandle, BotInfo, BotSupervisor, SendError, ShutdownSummary, spawn_bot};

/// Voice `context` bag for `POST /api/bug-reports` (PR #28).
///
/// Call [`bug_report_context`] / [`merge_voice_bug_context`] when filing a
/// report (or on a panic / error path that posts to the same sink). Keys
/// are camelCase strings; Music Bot's `musicBotLatency` / `logTail` are
/// left untouched.
pub use voice_bug_report::{
    KEY_CONNECTED_LOOP_STALL, KEY_ENCODE_ERROR, KEY_FIRST_FRAME_ON_WIRE_MS, KEY_FRAME_UNDERRUN,
    KEY_HANDSHAKE_DROPPED, KEY_SEND_AUDIO_ERROR, KEY_VOICE_LOG_TAIL, KEY_VOICE_STATE,
    acquire_test_lock, bug_report_context, merge_voice_bug_context, reset_for_tests,
    seed_for_tests,
};

/// PURA-359 — start the persistent yt-dlp resolver service so it is warm
/// (extractors imported) by the first `!play`. Call once at server boot.
/// Re-exported from `music-bot-audio` so the server crate can warm the
/// resolver without taking a direct dependency on the audio crate.
pub use music_bot_audio::resolver::warm_up as warm_resolver;

/// Stop the persistent yt-dlp resolver on a graceful exit: the Python
/// process is stopped and its socket and script are removed. A no-op when
/// it was never started. Re-exported for the same reason as
/// [`warm_resolver`].
pub use music_bot_audio::resolver::shutdown as shutdown_resolver;

/// Install the music-library jail root (`MUSIC_DIR`) for in-process
/// playback. The music unit binary calls
/// [`music_bot_audio::install_music_dir`] itself; the manager calls this
/// when it owns the send loop.
pub use music_bot_audio::install_music_dir;

/// In-process Music Bot latency / log ring for operator bug-report
/// `context` (`musicBotLatency`, `logTail`). Re-exported so the panel
/// server can install the tracing layer and snapshot without taking a
/// direct `music-bot-audio` dependency.
pub use music_bot_audio::bug_report;
