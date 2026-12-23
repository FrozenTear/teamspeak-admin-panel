//! Voice/chat transport boundary for the headless TS6 client.
//!
//! `crates/voice` implements [`VoiceChatTransport`]. This crate stays free
//! of `tsclientlib` so that dependency cannot cycle.
//!
//! Phase 1 covers DMs, pokes, channel chat, and channel moves. Phase 2
//! audio RX/TX lives on the optional [`VoiceAudioStream`] hook so Phase 1
//! implementors can leave [`VoiceChatTransport::audio`] at the default
//! `None`.

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::error::VoiceChatError;

/// Ephemeral TeamSpeak client id. Valid only for the current connection;
/// replies use this, isolation uses `ts_user_uid`.
pub type ClientId = u16;

/// Inbound events from the headless voice client.
///
/// Every variant that identifies a speaker carries both the ephemeral
/// `client_id` (for replies) and the cryptographic `ts_user_uid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceChatEvent {
    /// Private message to the bot.
    Dm {
        ts_server_uid: String,
        ts_user_uid: String,
        client_id: ClientId,
        channel_id: Option<i64>,
        text: String,
    },
    /// Poke targeted at the bot.
    Poke {
        ts_server_uid: String,
        ts_user_uid: String,
        client_id: ClientId,
        channel_id: Option<i64>,
        message: String,
    },
    /// Channel chat in the channel the bot currently occupies.
    ChannelChat {
        ts_server_uid: String,
        ts_user_uid: String,
        client_id: ClientId,
        channel_id: i64,
        text: String,
    },
    /// A client moved into or within the visible channel tree.
    ClientMoved {
        ts_server_uid: String,
        ts_user_uid: String,
        client_id: ClientId,
        from_channel_id: Option<i64>,
        channel_id: i64,
    },
    /// The bot (or a tracked client) disconnected.
    Disconnected {
        ts_server_uid: String,
        ts_user_uid: Option<String>,
        client_id: ClientId,
        reason: Option<String>,
    },
}

/// One inbound Opus packet tagged with the speaking client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundOpusFrame {
    pub ts_server_uid: String,
    pub ts_user_uid: String,
    pub client_id: ClientId,
    pub channel_id: i64,
    pub sequence: u16,
    pub opus: Vec<u8>,
}

/// One outbound Opus packet for playback into the bot's current channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundOpusFrame {
    pub opus: Vec<u8>,
}

/// Phase 2 audio hook. Phase 1 transports return `None` from
/// [`VoiceChatTransport::audio`].
#[async_trait]
pub trait VoiceAudioStream: Send + Sync {
    /// Next inbound per-speaker Opus frame. Implementations should drop
    /// the bot's own `client_id` before yielding.
    async fn recv_opus(&self) -> Result<InboundOpusFrame, VoiceChatError>;

    /// Play one outbound Opus frame into the current channel.
    async fn send_opus(&self, frame: OutboundOpusFrame) -> Result<(), VoiceChatError>;
}

/// Headless TS6 voice/chat client. Object-safe so the manager and a
/// standalone bridge can hold `Arc<dyn VoiceChatTransport>`.
#[async_trait]
pub trait VoiceChatTransport: Send + Sync {
    /// Send a private message to `client_id`.
    async fn send_dm(&self, client_id: ClientId, text: &str) -> Result<(), VoiceChatError>;

    /// Poke `client_id` with `message`.
    async fn send_poke(&self, client_id: ClientId, message: &str) -> Result<(), VoiceChatError>;

    /// Send channel chat to `channel_id`. The bot must occupy that channel.
    async fn send_channel_message(&self, channel_id: i64, text: &str)
    -> Result<(), VoiceChatError>;

    /// Join or move the bot into `channel_id`.
    async fn move_to_channel(&self, channel_id: i64) -> Result<(), VoiceChatError>;

    /// Subscribe to inbound [`VoiceChatEvent`]s.
    fn subscribe(&self) -> broadcast::Receiver<VoiceChatEvent>;

    /// Phase 2 audio RX/TX. Default is unwired.
    fn audio(&self) -> Option<&dyn VoiceAudioStream> {
        None
    }
}
