//! Bot config — PURA-118 WS-1.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::backoff::BackoffConfig;
use crate::perms::ChatCommandPolicy;

/// Per-bot configuration handed to `BotSupervisor::spawn`. The supervisor
/// stamps a `BotId` onto each spawn; everything else comes from here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotConfig {
    /// Display name in-channel.
    pub name: String,
    /// Server `host:port`.
    pub server_addr: String,
    /// On-disk path for the cached identity. Two simultaneous bots MUST
    /// use distinct paths (the on-disk format matches
    /// `ts6-voice-fixture::load_or_create_identity`).
    pub identity_path: PathBuf,
    /// Auto-connect on spawn. When `false`, the bot stays in
    /// `Disconnected` until a `Connect` command arrives.
    pub auto_connect: bool,
    /// Reconnect backoff schedule — applies to handshake retries AND to
    /// unexpected drops while online.
    pub backoff: BackoffConfig,
    /// Per-attempt handshake timeout. Default `30 s` matches
    /// `ts6-voice-prototype` and the fixture audio-E2E test.
    pub handshake_timeout: Duration,
    /// Capacity of the `BotEvent` broadcast channel. Larger = more
    /// late-subscriber tolerance, more memory. Default 64 events is
    /// plenty for the WS-5 / WS-6 surfaces.
    pub event_buffer: usize,
    /// PURA-396 — force the connected loop to run as a split **wire task**
    /// (sole `&mut Connection` owner, bounded per-iteration cost) +
    /// **control task** (chat / queue / pipeline lifecycle).
    ///
    /// Legacy: since issue #93 the split loop is the default for every bot,
    /// so `false` here no longer selects the single loop. The switch is the
    /// `VOICE_SPLIT_WIRE_TASK` env var: unset means the split loop, and an
    /// explicit falsy value (`0` / `false` / `no` / `off`) selects the single
    /// loop. `#[serde(default)]` so configs persisted before this field (the
    /// PURA-357 `music_bot_runtime` rows) still deserialize.
    #[serde(default)]
    pub voice_split_wire_task: bool,
    /// Who may use chat control commands (`!play`, `!skip`, `!vol`, …).
    /// Read-only commands stay open. `#[serde(default)]` gives a config
    /// without the field (a row saved before gating, or a push from an
    /// older panel) [`crate::DEFAULT_CHAT_COMMAND_POLICY`]. The live value
    /// is changed with `BotCommand::SetCommandPolicy`.
    #[serde(default)]
    pub command_policy: ChatCommandPolicy,
}

impl BotConfig {
    /// Helper for tests / examples — builds a config with defaults filled
    /// in around the two fields that always vary.
    pub fn new(name: impl Into<String>, identity_path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            server_addr: "127.0.0.1:9987".to_string(),
            identity_path: identity_path.into(),
            auto_connect: true,
            backoff: BackoffConfig::default(),
            handshake_timeout: Duration::from_secs(30),
            event_buffer: 64,
            voice_split_wire_task: false,
            command_policy: ChatCommandPolicy::default(),
        }
    }

    pub fn with_command_policy(mut self, policy: ChatCommandPolicy) -> Self {
        self.command_policy = policy;
        self
    }

    /// PURA-396 — set the legacy force-on flag for the split wire/control
    /// loop. Unset `VOICE_SPLIT_WIRE_TASK` already selects that loop, so
    /// passing `false` does not opt out. An explicit `0`, `false`, `no`, or
    /// `off` selects the single loop and beats a stored `true`. This field
    /// can only force the split on.
    pub fn with_voice_split_wire_task(mut self, on: bool) -> Self {
        self.voice_split_wire_task = on;
        self
    }

    pub fn with_server_addr(mut self, addr: impl Into<String>) -> Self {
        self.server_addr = addr.into();
        self
    }

    pub fn with_auto_connect(mut self, on: bool) -> Self {
        self.auto_connect = on;
        self
    }

    pub fn with_backoff(mut self, b: BackoffConfig) -> Self {
        self.backoff = b;
        self
    }

    pub fn with_handshake_timeout(mut self, d: Duration) -> Self {
        self.handshake_timeout = d;
        self
    }
}

/// Newtype over `u64` so the supervisor can hand back stable, copyable
/// IDs without pulling a `uuid` dependency into the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BotId(pub u64);

impl std::fmt::Display for BotId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bot-{:08x}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PURA-396 — the legacy force-on config field is `false` by default and
    /// flipped by the builder. Since issue #93 the split loop is the default
    /// regardless (see `bot.rs`, `DEFAULT_SPLIT_WIRE_TASK`); this field only
    /// matters as a force-on and must keep deserializing.
    #[test]
    fn voice_split_wire_task_config_field_defaults_false() {
        let cfg = BotConfig::new("bot", "/tmp/bot.identity");
        assert!(
            !cfg.voice_split_wire_task,
            "the legacy config field defaults to false"
        );
        assert!(
            BotConfig::new("bot", "/tmp/bot.identity")
                .with_voice_split_wire_task(true)
                .voice_split_wire_task,
        );
    }

    /// PURA-396 — `#[serde(default)]` keeps configs persisted before this
    /// field (the PURA-357 `music_bot_runtime` rows) deserializable: a
    /// JSON object with no `voice_split_wire_task` key loads as `false`.
    #[test]
    fn legacy_config_json_without_the_field_deserializes() {
        let mut value = serde_json::to_value(BotConfig::new("bot", "/tmp/bot.identity"))
            .expect("serialize BotConfig");
        value
            .as_object_mut()
            .expect("config serializes as a JSON object")
            .remove("voice_split_wire_task")
            .expect("the field is present in a fresh config");
        let restored: BotConfig =
            serde_json::from_value(value).expect("legacy JSON without the field must load");
        assert!(!restored.voice_split_wire_task);
    }

    /// A config persisted or pushed before command gating has no
    /// `command_policy`; it loads with the documented default.
    #[test]
    fn legacy_config_json_without_command_policy_gets_the_default() {
        let mut value = serde_json::to_value(
            BotConfig::new("bot", "/tmp/bot.identity")
                .with_command_policy(ChatCommandPolicy::Everyone),
        )
        .expect("serialize BotConfig");
        value
            .as_object_mut()
            .expect("config serializes as a JSON object")
            .remove("command_policy")
            .expect("the field is present in a fresh config");
        let restored: BotConfig = serde_json::from_value(value).expect("legacy JSON must load");
        assert_eq!(
            restored.command_policy,
            crate::perms::DEFAULT_CHAT_COMMAND_POLICY
        );
    }
}
