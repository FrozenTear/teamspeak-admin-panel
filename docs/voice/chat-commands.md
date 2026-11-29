# Music-bot in-channel chat commands

PURA-122 (WS-4 of [PURA-117 — Phase 4 epic][1]) ships a TS6 chat → BotCommand
bridge so operators in the bot's channel can drive playback without touching
the web UI.

[1]: ../../crates/voice/src/chat.rs

## Where it lives

- **Parser**: `crates/voice/src/chat.rs::parse` — pure-functional, fully
  unit-tested. Returns `ParsedCommand` or `ParseError`.
- **Dispatcher**: `crates/voice/src/chat.rs::dispatch` — async; lowers the
  parsed command into `BotCommand` / store mutations and posts a single
  short channel-chat reply.
- **Wire-in point**: `crates/voice/src/bot.rs::run_connected_loop` extracts
  `MessageTarget::Channel` events from each `StreamItem::BookEvents`,
  filters out the bot's own client id, and runs them through
  `chat::dispatch`.

## Command table

| Command            | Effect                                              | Today's behaviour                                                                                                |
| ------------------ | --------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `!radio <name|url|yt:…>`| Replace queue with a radio source; auto-play     | Clears queue, enqueues (URL, `yt:` search, or library lookup by title), emits `QueueChanged` + `NowPlaying`. Replies `radio: …` |
| `!play <url|yt:…|name>` | Enqueue + start if idle                           | Enqueues (URL, `yt:` YouTube search, or library lookup). Empty queue → `NowPlaying`. Replies `playing:` / `queued:` |
| `!stop`            | Stop playback, clear queue                          | Tears down the live pipeline + clears queue + `QueueEmpty`. Replies `stopped`                                    |
| `!pause`           | Pause current track                                 | Parks the live pipeline (sibling stops sending frames; pipeline stays spawned). Replies `paused`                 |
| `!resume` / `!unpause` | Resume a paused track                           | Un-parks the live pipeline. Replies `resumed`                                                                    |
| `!skip` / `!next`  | Drop current track, advance                         | Pops queue head, fires `QueueChanged` + `NowPlaying` / `QueueEmpty`. Replies `skipped → …`                        |
| `!prev`            | Replay previous track if available                  | No queue history yet (forward-only queue ships in PURA-121). Replies "previous track not yet supported"          |
| `!vol <0..100>`    | Per-bot volume                                      | Emits `AudioCommand::SetVolume(v/100)` stub. Replies `volume <v>`. (Real volume control lands in WS-2.)          |
| `!np`              | Reply with now-playing                              | Reads `MusicBotStore::queue_current`. Replies `now playing: <title>` or `queue is empty`                         |
| `!queue`           | List upcoming tracks                                | Replies `now: <head>` then up to 10 upcoming titles (each cut to 60 chars, the whole reply kept within TeamSpeak's 1024-byte message limit) and `… and N more`                    |
| `!help`            | List the commands the invoker may use               | Read-only commands always; control commands only when the invoker passes the bot's policy, else the reason       |

### Source resolution

`!radio` and `!play` accept one of:

- a URL — anything starting with `http://` or `https://` (case-insensitive)
  is enqueued as `AudioSource::Url(...)` verbatim;
- a YouTube search — `yt:` or `youtube:` followed by free-text (e.g.
  `!play yt: red leather last call`). The query is wrapped as
  `ytsearch1:<query>`, which yt-dlp resolves to the top YouTube hit and
  streams through the normal URL path — no link needed (PURA-353). An
  empty query (`yt:` with nothing after it) gets a single error reply;
- a name — looked up against the bot's library (`MusicBotStore::library_list`)
  by exact case-insensitive title match. No fuzzy / prefix search on the
  library yet. If no entry matches, the bot replies
  `no library entry titled `<arg>``.

## Parser tolerances

- Lines without a leading `!` are silently ignored (chat noise must not echo
  back "unknown command").
- Verbs are matched case-insensitively (`!Stop` ≡ `!stop` ≡ `!STOP`).
- Leading and trailing whitespace is trimmed. Inner whitespace inside an
  arg is preserved (`!play song with spaces` → arg = "song with spaces").
- Unknown verbs (`!foo`) are silent — same rationale.
- Empty after the prefix (`!`, `   !   `) is silent.
- `!vol` argument must be 0..=100 — anything else replies
  ``!vol argument must be 0..=100, got `<arg>` ``.
- Missing required args (`!play`, `!radio`, `!vol` with no value) reply
  ``!<verb>` requires an argument``.

## Permissions

Commands split into two classes:

- **Read-only** — `!help`, `!np`, `!queue`. Open to everyone who can type
  in the bot's channel.
- **Control** — `!play`, `!radio`, `!stop`, `!pause`, `!resume`, `!skip`
  / `!next`, `!prev`, `!vol`. The invoker must pass the bot's chat-command
  policy (`ChatCommandPolicy`, `crates/shared/src/music_bots.rs`):

| `mode`       | Who may use control commands                                                        |
| ------------ | ----------------------------------------------------------------------------------- |
| `everyone`   | Anyone in the channel (the behaviour before gating existed)                         |
| `registered` | Anyone with a server group other than the server's default group (Guest)           |
| `groups`     | Members of one of `serverGroupIds`. An **empty** list turns chat control off        |

The invoker's server groups are read from the bot's own connection book
(`Client::server_groups`, kept current by the server's
`notifyclientservergroupadded/removed`) when the line arrives. No query is
sent per message. An invoker the bot cannot see on its client list is
refused unless the mode is `everyone`.

A refused command does nothing and gets one reply that says why, for
example `Refused !skip: only members of server groups #6, #9 can control
this bot. Ask a server admin to add you, or to change the bot's allowed
groups in the panel.`

**Default.** A bot with no stored policy (every bot saved before gating,
and every new bot until it is changed) runs with
`DEFAULT_CHAT_COMMAND_POLICY = registered`, defined once in
`crates/shared/src/music_bots.rs`. Guests are refused; anyone the server
has given a group, admins included, keeps working.

**No admin lock-out.** The policy gates chat only. The panel's music
controls never pass through it, so a panel admin can always drive the bot
and change the policy, including from `groups` with an empty list.

**Changing it.** `GET` / `PUT /api/music-bots/{id}/command-policy` (see
`music-bots-api.md`). A change is stored on the bot's `music_bot_runtime`
row (migration 0021) and applies to the next chat line without a
reconnect. There is no panel control yet; the API is the only way to set it.

**Summon clients** follow the saved bots on their server: a caller any
saved bot there would obey may summon a client and use control commands
in its channel; anyone else gets the same kind of reply (a private message
when the refusal happens as the summon client finds the caller). `!help`
works in a summon client's channel too.

## Reply policy

Every successfully-parsed command sends exactly one reply message via
`Connection::send_message(MessageTarget::Channel, …)`. Replies are
short — no emoji, no leading `!` (so a sibling bot in the channel can't
loop on its own output). `!queue` is the one multi-line reply, bounded to
11 lines. Refusals start with `Refused !<verb>:`, so they never begin
with `!`: another saved bot in the channel would otherwise parse
`!stop refused: …` as `!stop`, and two bots that both refuse would answer
each other forever.

User-visible parse errors (`MissingArg`, `BadVolume`) reply with the
error's `Display` impl. `Empty` and `Unknown` are silent by design.

## Self-host operator notes

- Bring up the TS6 fixture: `podman-compose --profile ts6-fixture up -d ts6-fixture`
  (still uses `--network=host` per `docs/ts6-fixture.md`).
- The bot must be in a channel for chat commands to reach it — it auto-joins
  the server's default channel on connect (see `BotEvent::Connected
  { default_channel }`), and `BotCommand::JoinChannel(...)` moves it.
- Only `MessageTarget::Channel` is wired today. Server-wide chat
  (`MessageTarget::Server`) and private chat (`MessageTarget::Client`) are
  intentionally not handled; that's an explicit follow-up alongside the
  permission model.

## Test coverage

- Unit: `cargo test -p music-bot --lib chat::` — every command in the
  table plus arg validation.
- Integration: `tests/chat_bridge_e2e.rs`, gated by the `lifecycle-e2e`
  feature + `TS6_VOICE_FIXTURE=1`. Spawns the music-bot plus a raw
  `tsclientlib::Connection` operator into the same channel, sends `!np` /
  `!play` / `!stop` as real TS6 chat, and asserts both the bot's
  `BotEvent` broadcast AND the operator's incoming reply line. Run:

  ```sh
  podman-compose --profile ts6-fixture up -d ts6-fixture
  TS6_VOICE_FIXTURE=1 cargo test -p music-bot \
      --features lifecycle-e2e -- music_bot::chat_bridge_e2e \
      --ignored --nocapture
  ```
