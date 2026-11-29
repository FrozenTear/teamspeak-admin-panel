-- Music-bot chat-command policy: who may use a saved bot's chat control
-- commands (`!play`, `!skip`, `!vol`, ...). Read-only commands (`!help`,
-- `!np`, `!queue`) stay open to everyone in the bot's channel.
--
-- `commandMode`   'everyone' | 'registered' | 'groups'
-- `commandGroups` server group ids, used when the mode is 'groups'. An
--                 empty list turns chat control off for that bot.
--
-- No backfill. A row without a mode (every bot saved before this
-- migration) gets `DEFAULT_CHAT_COMMAND_POLICY` in
-- `crates/shared/src/music_bots.rs` when the panel reads it, so the
-- default for existing bots is decided in that one constant, not here.

DEFINE FIELD commandMode ON music_bot_runtime TYPE option<string>
    ASSERT $value = NONE OR $value IN ['everyone', 'registered', 'groups'];
DEFINE FIELD commandGroups ON music_bot_runtime TYPE option<array<int>>;
