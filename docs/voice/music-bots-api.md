# Music-bot REST API (PURA-117 / PURA-123 WS-5)

This is the wire contract the FE-PAGES Dioxus UI (WS-6) and any external automation drives the music-bot product through. Every endpoint speaks JSON in and JSON out, lives under `/api`, and authenticates via the same `Authorization: Bearer <jwt>` header as the rest of `ts6-manager-server` — see `crates/ts6-manager-server/src/auth/extractors.rs`.

The wire types are defined once in [`ts6_manager_shared::music_bots`](../../crates/shared/src/music_bots.rs); the FE imports them directly so a renamed field shows up as a compile error on both sides.

## Conventions

- **Auth**: `RequireAuth` extractor on every endpoint (one fresh DB lookup per call, per spec §6.4.1). Multi-tenant / per-bot ACLs are flagged for follow-up on the parent epic — every authenticated user can drive every bot today. The `/events` SSE is the exception (see below): it also accepts `?token=<access_jwt>` because browser `EventSource` cannot set `Authorization` headers.
- **JSON keys**: camelCase on the wire, snake_case in Rust.
- **Error envelope** (every non-2xx): `{ "error": "<message>", "code": "<class>", "details": "<optional>" }`. `code` is one of `validation`, `not_found`, `conflict`, `queue_full`. Unknown codes render as a generic error in the FE.
- **Timestamps**: ISO 8601 / RFC 3339, UTC (`chrono::DateTime<Utc>`).
- **IDs**: numeric (`u64`), serialised as bare JSON numbers via `#[serde(transparent)]`.
- **Pagination**: not implemented in WS-5; `/music-requests` accepts `limit`. The library/playlist endpoints return the full list — fine for the in-memory store, will gain pagination alongside the SurrealDB swap.

### `AudioSource` shape

Externally-tagged enum; wire-format:

```json
{ "kind": "url",         "url":  "https://example.com/song.mp3" }
{ "kind": "libraryPath", "path": "lo-fi/track.mp3" }
```

### `BotState` shape

Snake-case strings: `"disconnected" | "connecting" | "connected" | "in_channel" | "disconnecting" | "playing"`. The `playing` value is a route-layer synthesis when the bot is online AND has a `nowPlaying` track; the underlying lifecycle FSM does not include `Playing` (audio dispatch lives in WS-2).

## Endpoints

### `/music-bots` — bot CRUD + lifecycle

| Method | Path | Body | Response | Notes |
| --- | --- | --- | --- | --- |
| `GET` | `/api/music-bots` | — | `200 [MusicBotSummary]` | All tracked bots, sorted by id. |
| `POST` | `/api/music-bots` | `CreateBotRequest` | `201 MusicBotSummary` | Stamps a `BotId`, spawns the actor, optionally auto-connects. |
| `GET` | `/api/music-bots/{id}` | — | `200 MusicBotDetail` | Includes the queue snapshot. `404` if the bot is not tracked. |
| `DELETE` | `/api/music-bots/{id}` | — | `204` | `Shutdown` — actor task is awaited before the response. `404` for unknown id. |
| `POST` | `/api/music-bots/{id}/connect` | — | `202` | Dispatches `BotCommand::Connect`. Idempotent in-flight (no-op when already connected). |
| `POST` | `/api/music-bots/{id}/disconnect` | — | `202` | Dispatches `BotCommand::Disconnect`. |
| `POST` | `/api/music-bots/{id}/join` | `JoinChannelRequest` | `202` | Dispatches `BotCommand::JoinChannel`. |
| `POST` | `/api/music-bots/{id}/leave` | — | `202` | Dispatches `BotCommand::LeaveChannel`. |
| `GET` | `/api/music-bots/{id}/events` | — | `text/event-stream` | SSE stream of `BotEventWire` events. Tagged `type` discriminator. 15 s keep-alive. Auth: `Authorization: Bearer` **or** `?token=<access_jwt>` (same access-JWT path as `/api/ws`). |
| `GET` | `/api/music-bots/{id}/command-policy` | — | `200 ChatCommandPolicyResponse` | Who may use the bot's chat control commands: `{ "botId", "policy": {"mode": "everyone" \| "registered" \| "groups", "serverGroupIds"?: [..]}, "isDefault" }`. `isDefault` is true when nothing is stored. Same visibility as the detail route. |
| `PUT` | `/api/music-bots/{id}/command-policy` | `ChatCommandPolicy` | `200 ChatCommandPolicyResponse` | Moderator+ with server write access. Stores the policy (group ids sorted/deduped; id `0` or more than 64 ids → `400`) and applies it live, including to the server's summon clients. Audited as `music_bot.command_policy`. See `chat-commands.md#permissions`. |
| `GET` | `/api/music-bots/bug-report-context` | — | `200 MusicBotBugReportContext` | In-process snapshot for operator bug reports. See [Bug-report context](#bug-report-context). |

### Audio control (PURA-126 WS-6 follow-up)

Each route lowers to a `BotCommand::Audio(...)` dispatch through the bot supervisor. Routes return `202 Accepted` when the dispatch reaches the actor; `404` when the bot id isn't tracked.

| Method | Path | Body | Lowers to | Notes |
| --- | --- | --- | --- | --- |
| `POST` | `/api/music-bots/{id}/play` | `PlayRequest` | `Audio(Play{source})` | Bypasses the queue. Writes a `MusicRequest` row (`trackId: null`, `title` falls back to the source URL/path). |
| `POST` | `/api/music-bots/{id}/pause` | — | `Audio(Pause)` | |
| `POST` | `/api/music-bots/{id}/resume` | — | `Audio(Resume)` | |
| `POST` | `/api/music-bots/{id}/stop` | — | `Audio(Stop)` | |
| `POST` | `/api/music-bots/{id}/skip-next` | — | `Audio(SkipNext)` | |
| `POST` | `/api/music-bots/{id}/skip-prev` | — | `Audio(SkipPrev)` | |
| `POST` | `/api/music-bots/{id}/volume` | `SetVolumeRequest` | `Audio(SetVolume(gain))` | `gain` is the same dBFS-ish unit `music_bot::AudioCommand::SetVolume(f32)` uses; WS-2 picks the exact scale. |

### Direct queue mutation (PURA-126 WS-6 follow-up)

Each route lowers to a `BotCommand::Queue(...)` dispatch. The bot actor performs the store mutation and emits `QueueChanged` / `NowPlaying` / `QueueEmpty` events. Returns `202` on dispatch; `200` with the new queue snapshot for `reorder`.

| Method | Path | Body | Lowers to | Notes |
| --- | --- | --- | --- | --- |
| `POST` | `/api/music-bots/{id}/queue` | `EnqueueTrackRequest` | `Queue(Enqueue(NewTrack))` | Writes a `MusicRequest` row (`trackId: null`; the actor mints the queue id asynchronously — consumers wanting it pick it off the SSE `QueueChanged` event). |
| `DELETE` | `/api/music-bots/{id}/queue` | — | `Queue(Clear)` | |
| `DELETE` | `/api/music-bots/{id}/queue/{trackId}` | — | `Queue(Remove(TrackId))` | |
| `POST` | `/api/music-bots/{id}/queue/reorder` | `ReorderQueueRequest` | `Queue(Reorder(Vec<TrackId>))` | `200 [Track]` — peeks the store after dispatch. SSE `QueueChanged` is the authoritative live signal; the response body is convenience for the FE's optimistic render. |
| `POST` | `/api/music-bots/{id}/queue/advance` | — | `Queue(Advance)` | |

Sample — create + join:

```bash
TOKEN=eyJ...
curl -s -X POST http://localhost:3000/api/music-bots \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name":"DJ-Bot","serverAddr":"127.0.0.1:9987","autoConnect":true}'
# → 201 { "id": 1, "name": "DJ-Bot", "serverAddr": "127.0.0.1:9987",
#          "state": "connecting", "nowPlaying": null }

curl -s -X POST http://localhost:3000/api/music-bots/1/join \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"channelId":42}'
# → 202
```

### `/music-library` — per-bot saved sources

| Method | Path | Body / Query | Response |
| --- | --- | --- | --- |
| `GET` | `/api/music-library?bot={id}&tag={tag}` | `tag` optional, exact match | `200 [LibraryEntry]` |
| `POST` | `/api/music-library` | `{ "bot": <id>, ...AddLibraryEntryRequest }` | `201 LibraryEntry` |
| `PATCH` | `/api/music-library/{trackId}` | `{ "bot": <id>, ...PatchLibraryEntryRequest }` | `200 LibraryEntry` |
| `DELETE` | `/api/music-library/{trackId}?bot={id}` | — | `204` |

`PATCH` is read-modify-write — the route deletes the existing entry and inserts a fresh one with the patched fields, so the returned `LibraryEntry` carries a new `id`.

### `/playlists` — per-bot playlist CRUD

| Method | Path | Body / Query | Response |
| --- | --- | --- | --- |
| `GET` | `/api/playlists?bot={id}` | — | `200 [PlaylistSummary]` |
| `POST` | `/api/playlists` | `CreatePlaylistRequest` | `201 PlaylistSummary` |
| `GET` | `/api/playlists/{name}?bot={id}` | — | `200 PlaylistDetail` |
| `PATCH` | `/api/playlists/{name}?bot={id}` | `{"newName":"..."}` | `200 PlaylistSummary` |
| `DELETE` | `/api/playlists/{name}?bot={id}` | — | `204` |
| `POST` | `/api/playlists/{name}/tracks` | `{ "bot": <id>, ...AddTrackRequest }` | `201 Track` |
| `DELETE` | `/api/playlists/{name}/tracks/{trackId}?bot={id}` | — | `204` |
| `POST` | `/api/playlists/{name}/enqueue?bot={id}` | — | `200 PlaylistDetail` |

`POST /enqueue` dispatches `BotCommand::Queue(EnqueuePlaylist)` at the bot actor and stamps a `MusicRequest` row per track in the request log.

### `/radio-stations` — radio-source presets

Backed by the per-bot library — each station is a `LibraryEntry` carrying the `radio` marker tag (constant `RADIO_TAG` in shared). DELETE / play refuse to operate on entries that are not tagged `radio` so the same id space stays unambiguous.

| Method | Path | Body / Query | Response |
| --- | --- | --- | --- |
| `GET` | `/api/radio-stations?bot={id}` | — | `200 [RadioStation]` |
| `POST` | `/api/radio-stations` | `CreateRadioStationRequest` | `201 RadioStation` |
| `DELETE` | `/api/radio-stations/{id}?bot={id}` | — | `204` |
| `POST` | `/api/radio-stations/{id}/play?bot={id}` | — | `202` |

`POST /play` dispatches `BotCommand::Audio(Play{source})` directly, bypassing the queue. The request log gets a row with `trackId: null`.

### `/music-requests` — request log (read-only)

| Method | Path | Query | Response |
| --- | --- | --- | --- |
| `GET` | `/api/music-requests` | `bot`, `requestedBy`, `since`, `until`, `limit` | `200 [MusicRequest]` |

Returned newest-first. Rows land here as a side-effect of:

- `POST /playlists/{name}/enqueue` (one row per track)
- `POST /radio-stations/{id}/play` (one row, `trackId: null`)
- `POST /music-bots/{id}/play` (one row, `trackId: null`, title falls back to the source URL/path) — PURA-126
- `POST /music-bots/{id}/queue` (one row, `trackId: null`) — PURA-126
- WS-4 chat commands (queue / now-playing / playlist enqueue ops)

WS-5 stores the log in-process (cap: 1 000 rows, oldest dropped first); the SurrealDB-backed swap is a follow-up under the parent epic.

## Error model

All error bodies use the shared envelope:

```json
{ "error": "name must not be empty", "code": "validation" }
```

Mapping to status codes:

| Code | HTTP | Trigger |
| --- | --- | --- |
| `validation` | 400 | Empty / malformed required field, illegal id, etc. |
| `not_found` | 404 | Bot / playlist / library entry / station does not exist. |
| `conflict` | 409 | Duplicate playlist name on `POST /playlists`. |
| `queue_full` | 503 | Bot's command queue is at capacity (transient). |

Untagged 5xx responses still match the same envelope shape so the FE can render a generic toast without branching on `code`.

## SSE event stream

`GET /api/music-bots/{id}/events` opens an `event-stream` response. Auth matches the operator WebSocket handshake: pass the access JWT as `Authorization: Bearer <jwt>` **or** as `?token=<jwt>`. Browser `EventSource` cannot set headers, so the Panel should open:

```
GET /api/music-bots/{id}/events?token=<access_jwt>
```

(`encodeURIComponent` the JWT). Other music-bot REST routes stay Bearer-only.

Each event is a JSON object; the discriminator is `"type"`:

```json
{ "type": "stateChanged", "from": "connecting", "to": "connected" }
{ "type": "joinedChannel", "channelId": 42 }
{ "type": "queueChanged", "len": 3, "current": { "id": 7, "title": "Song", … } }
{ "type": "nowPlaying",   "track":  { "id": 7, "title": "Song", … } }
{ "type": "queueEmpty" }
{ "type": "playlistChanged", "name": "lo-fi-radio" }
{ "type": "libraryChanged" }
{ "type": "error", "message": "audio command Stop not implemented in WS-1" }
```

Lagged subscribers (slow client + bursty events) are silently dropped; the FE refetches `/music-bots/{id}` on lag.

## Bug-report context

Music Bot contributes two suggested `POST /api/bug-reports` `context` keys (API PR #28 — locked wire; this seat is additive):

| Key | Source | Shape |
| --- | --- | --- |
| `musicBotLatency` | recent `music_bot_latency` stages (`resolver_warm_retry`, `resolver_resolved`, `first_frame_on_wire`, …) | one line per stage: `stage elapsed_ms=<n\|-> retry=0\|1` |
| `logTail` | short in-process tail of those structured lines (plus related `yt_dlp` WARN+) | one line per event, secrets redacted |

There is no process-wide tracing ring in #28. Music Bot keeps its own bounded in-process ring (`music_bot_audio::bug_report`), fed by a `tracing` layer installed in `logging::init`. Values stay well under the shared 4k-per-value / 32 KiB caps.

**How Panel / API get the bag**

1. **Server-side enrichment (preferred).** A request middleware on the finished router watches `POST /api/bug-reports`. If `context.musicBotLatency` / `context.logTail` are absent, it merges the current snapshot, then #28's existing validator caps the result. Panel-supplied keys are not overwritten.
2. **Explicit snapshot.** `GET /api/music-bots/bug-report-context` (`RequireAuth`) returns `{ "musicBotLatency": "…", "logTail": "…" }` so the upcoming Panel Report-bug PR can preview or attach the same strings.

```json
{
  "musicBotLatency": "resolver_warm_retry elapsed_ms=- retry=1\nresolver_resolved elapsed_ms=1840 retry=0\nfirst_frame_on_wire elapsed_ms=2105 retry=0",
  "logTail": "music_bot_latency stage=resolver_resolved elapsed_ms=1840 warm yt-dlp resolver returned direct media URL"
}
```

## Out of scope (flagged for follow-up)

- Multi-tenant / org scoping. RBAC granularity is "any authenticated user" today.
- WebSocket push beyond SSE — every other live-state surface in the manager is `axum::extract::ws`, but WS-5 stays SSE-only because the FE consumes it via the browser's native `EventSource`.
- Persistence. The supervisor + request log both run in-process; restarting the binary loses every bot, queue, library entry, playlist, and request row. The SurrealDB swap is queued under the parent epic alongside the existing repo-pattern.
