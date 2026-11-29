#!/usr/bin/env python3
"""PURA-359 — persistent yt-dlp resolver service.

A long-lived process that imports ``yt_dlp`` **once** at boot and keeps its
extractor registry warm, then resolves tracks on demand. PURA-355 measured
~2.0 s of every ``!play`` resolution as pure yt-dlp *process startup*
(extractor-registry import) — local CPU/disk, paid fresh on every track.
Embedding ``yt_dlp.YoutubeDL`` in a warm process moves that cost to a
one-time boot expense.

This script is embedded in the manager binary (``include_str!``) and written
to disk + spawned by ``crates/music-bot-audio/src/resolver.rs``, so the
script and the binary that supervises it never drift.

PURA-360 additionally turns on yt-dlp's per-player-revision preprocessed-player
cache (``_enable_preprocessed_player_cache`` below) so the expensive YouTube
``base.js`` parse is paid once per player revision rather than once per
``!play``. THE-943 then pays that once-per-revision parse at *boot*
(``_prewarm`` below) so the first real ``!play`` is already warm.

Protocol — one JSON request per connection, one JSON response, newline
terminated, connection then closed by the server:

    request  : {"op":"resolve","url":"...","cookie_file":"/path"|null}
               {"op":"ping"}
    partial  : {"ok":true,"partial":true,"video_id":"...","phase":"search_fetch","ms":N}
               (THE-942 — a search streams this the moment phase 1 resolves the
                video_id, before phase 2 runs; zero or more partials precede the
                final reply. A non-streaming client ignores it.)
               {"ok":true,"partial":true,"phase":"prewarm","warming":true}
               (boot ``_prewarm`` is still in flight — the Rust client holds
                its 15 s resolve budget until ``prewarm_done``)
               {"ok":true,"partial":true,"phase":"prewarm_done","warming":false}
    response : {"ok":true,"direct_url":"...","title":"...","duration":N}
               {"ok":true,"pong":true,"yt_dlp_version":"..."}
               {"ok":false,"error":"..."}
"""

import json
import os
import select
import shutil
import signal
import socketserver
import stat
import sys
import tempfile
import threading
import time


def _private_cookie_path(src):
    """Copy ``src`` to a mode-0600 temp file.

    yt-dlp's ``cookiefile`` / ``--cookies`` rewrites that path when
    ``YoutubeDL`` closes. Concurrent resolves must not share the operator
    upload, or the exit write-back truncates it.
    """
    fd, path = tempfile.mkstemp(prefix="yt-cookies-", suffix=".txt")
    os.close(fd)
    try:
        shutil.copyfile(src, path)
        os.chmod(path, 0o600)
    except Exception:
        try:
            os.unlink(path)
        except OSError:
            pass
        raise
    return path


def _self_check_private_cookies():
    """Prove two snapshots can be rewritten without touching the upload."""
    fd, src = tempfile.mkstemp(prefix="yt-cookies-upload-", suffix=".txt")
    os.close(fd)
    original = (
        b"# Netscape HTTP Cookie File\n"
        b".youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n"
    )
    copies = []
    try:
        with open(src, "wb") as handle:
            handle.write(original)
        copies.append(_private_cookie_path(src))
        copies.append(_private_cookie_path(src))
        if len(set(copies)) != 2 or src in copies:
            raise SystemExit("private cookie paths were not distinct")
        with open(copies[0], "wb") as handle:
            handle.write(b"CORRUPT")
        with open(src, "rb") as handle:
            if handle.read() != original:
                raise SystemExit("upload cookie jar was rewritten")
        with open(copies[1], "rb") as handle:
            if handle.read() != original:
                raise SystemExit("second copy did not match the upload")
        mode = stat.S_IMODE(os.stat(copies[0]).st_mode)
        if mode & 0o077:
            raise SystemExit(
                "private cookie copy is group/world accessible: %o" % mode
            )
    finally:
        for path in copies:
            try:
                os.unlink(path)
            except OSError:
                pass
        try:
            os.unlink(src)
        except OSError:
            pass
    print("OK: private cookie copies", file=sys.stderr)


# Run before importing yt_dlp so the cookie check does not need the zipapp.
# A socket path (the production argv) must not take this branch.
if __name__ == "__main__" and sys.argv[1:] == ["--self-check-cookies"]:
    _self_check_private_cookies()
    raise SystemExit(0)


# The resolver must not outlive the process that spawned it. A server
# killed by SIGTERM (no handler) or SIGKILL never runs its ``kill_on_drop``,
# and each orphan held up to ~100 MiB plus a .py/.sock pair in /tmp.
# Three exits, any one is enough:
#   - SIGTERM / SIGINT / SIGHUP: the supervisor's own stop, or the
#     PR_SET_PDEATHSIG it installs before exec.
#   - EOF on stdin: the supervisor keeps the write end of a pipe open for
#     as long as it runs; the kernel closes it when the parent dies for any
#     reason. Only when ``TS6_RESOLVER_PARENT_PIPE=1`` says stdin is that
#     pipe, so a manual run with a terminal or /dev/null on stdin is not
#     ended by it.
#   - the parent pid changed (reparented to init or a subreaper).
# Each exit removes the socket and, when it is the temp copy the
# supervisor wrote, this script. Installed before ``import yt_dlp`` so a
# parent that dies during the slow import is still noticed.
_PARENT_PIPE_ENV = "TS6_RESOLVER_PARENT_PIPE"
_TEMP_SCRIPT_PREFIX = "ts6-yt-resolver-"
_owned_paths = []


def _remove_owned_files():
    for path in _owned_paths:
        try:
            os.unlink(path)
        except OSError:
            pass


def _exit_now(*_args):
    _remove_owned_files()
    os._exit(0)


def _watch_parent(parent_pid, use_pipe):
    while True:
        if use_pipe:
            try:
                ready, _, _ = select.select([0], [], [], 1.0)
            except (OSError, ValueError):
                ready, use_pipe = [], False
            if ready:
                try:
                    data = os.read(0, 4096)
                except OSError:
                    data = b""
                if not data:
                    break
                continue
        else:
            time.sleep(1.0)
        if os.getppid() != parent_pid:
            break
    print("yt-resolver: parent process is gone — exiting", file=sys.stderr, flush=True)
    _exit_now()


def _install_parent_guard(sock_path):
    _owned_paths.append(sock_path)
    script = os.path.abspath(__file__)
    if os.path.basename(script).startswith(_TEMP_SCRIPT_PREFIX):
        _owned_paths.append(script)
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, _exit_now)
    use_pipe = os.environ.get(_PARENT_PIPE_ENV) == "1"
    threading.Thread(
        target=_watch_parent,
        args=(os.getppid(), use_pipe),
        name="parent-watch",
        daemon=True,
    ).start()


if __name__ == "__main__" and len(sys.argv) == 2:
    _install_parent_guard(sys.argv[1])


def _load_yt_dlp():
    """Import the ``yt_dlp`` module, warming its extractor registry once.

    The container ships the yt-dlp *zipapp* (a zip-importable Python
    archive) at ``/usr/local/bin/yt-dlp`` — the exact artifact the
    subprocess fallback (``source/url.rs``) runs. Importing the module from
    that same zipapp keeps the warm resolver and the fallback on
    byte-identical yt-dlp, and a manager restart after an image upgrade
    re-imports the new zipapp for free. A dev host with a pip-installed
    ``yt_dlp`` is served by the bare-import branch.
    """
    try:
        import yt_dlp  # noqa: F401

        return yt_dlp
    except ImportError:
        pass
    zipapp = os.environ.get("YT_DLP_ZIPAPP", "/usr/local/bin/yt-dlp")
    sys.path.insert(0, zipapp)
    import yt_dlp  # noqa: F401

    return yt_dlp


yt_dlp = _load_yt_dlp()


def _enable_preprocessed_player_cache():
    """PURA-360 — turn on the per-player-revision preprocessed-player cache.

    Every ``!play`` of a YouTube URL runs a JS challenge: yt-dlp's EJS
    provider hands the player ``base.js`` (~2.7 MB) to ``deno``, which parses
    and *preprocesses* it before solving the ``n`` / signature transforms.
    PURA-355 measured that solve as the largest phase of the resolution
    floor. The preprocessing — not deno's process start (~60 ms) — is the
    cost: parsing a 2.7 MB script in V8 on every track.

    yt-dlp's ``_real_bulk_solve`` *already* knows how to cache the
    preprocessed player, keyed by player URL, and skip the parse on a hit —
    but ships it disabled (``_ENABLE_PREPROCESSED_PLAYER_CACHE = False``,
    upstream rationale: "files are large and we do not support rotation").

    For a long-lived resolver the trade-off inverts:

      * The player revision is embedded in the cache key (the player URL is
        ``.../s/player/<rev>/...base.js``), so a revision bump is automatic
        invalidation — a new key, never a stale solve. "Rotation" is free.
      * The revision is stable for days, so after the first ``!play`` every
        later one reuses the cached preprocessed player.
      * The ~3.7 MB cache files are bounded: one per player revision, on the
        container's ephemeral fs, and the manager restarts on every image
        upgrade — a handful of files per container lifetime.

    Measured on contabo-dev, same player, warm process: enabling this cut
    the deno JS-challenge phase ~2.4 s -> ~1.1 s and the whole resolve
    ~5.1 s -> ~2.4 s on a cache hit.

    Flipping the class flag reuses yt-dlp's own tested load/store path — no
    fork of the solver. ``YT_NSIG_CACHE_DISABLE`` pins playback back to the
    stock cold-solve behaviour. A future yt-dlp that renames or drops the
    flag degrades to stock behaviour rather than erroring: we only set an
    attribute that already exists.
    """
    if os.environ.get("YT_NSIG_CACHE_DISABLE"):
        print(
            "yt-resolver: preprocessed-player cache disabled (YT_NSIG_CACHE_DISABLE)",
            file=sys.stderr,
            flush=True,
        )
        return
    try:
        from yt_dlp.extractor.youtube.jsc._builtin.ejs import EJSBaseJCP
    except Exception as exc:  # noqa: BLE001 — any import failure → stay on stock behaviour
        print(
            "yt-resolver: EJS JS-challenge provider not importable (%s) — "
            "preprocessed-player cache not enabled" % (exc,),
            file=sys.stderr,
            flush=True,
        )
        return
    if not hasattr(EJSBaseJCP, "_ENABLE_PREPROCESSED_PLAYER_CACHE"):
        print(
            "yt-resolver: yt-dlp has no _ENABLE_PREPROCESSED_PLAYER_CACHE flag — "
            "preprocessed-player cache not enabled (yt-dlp internals changed?)",
            file=sys.stderr,
            flush=True,
        )
        return
    EJSBaseJCP._ENABLE_PREPROCESSED_PLAYER_CACHE = True
    print(
        "yt-resolver: per-player-revision preprocessed-player cache enabled (PURA-360)",
        file=sys.stderr,
        flush=True,
    )


_enable_preprocessed_player_cache()


def _yt_dlp_version():
    try:
        return yt_dlp.version.__version__
    except Exception:  # noqa: BLE001
        return "unknown"


def _extract_track(info):
    """Pull a direct ``bestaudio`` URL + metadata out of an extract_info result.

    PURA-368 — a watch URL (``https://youtu.be/<id>``) resolves to a video
    info dict carrying a top-level ``url``. A YouTube *search* query
    (``!play yt:`` → ``ytsearch1:<query>``, PURA-353) or a playlist URL
    resolves instead to a ``_type: playlist`` dict whose per-video info
    dicts live under ``entries``. yt-dlp processes search/playlist entries
    fully — the nsig/signature challenge runs on the picked video as part
    of ``extract_info`` — so the first non-empty entry already carries the
    resolved direct URL; descend into it rather than re-resolving.

    Before this fix the search path looked only at the playlist's
    (absent) top-level ``url``, raised "no direct media URL", and the
    caller fell back to a cold ``yt-dlp`` subprocess that re-ran the whole
    search — the warm resolver did the full (multi-second) work and threw
    it away. Returns ``None`` when no entry yields a playable URL.
    """
    if info is None:
        return None
    entries = info.get("entries")
    if entries is not None:
        for entry in entries:
            track = _extract_track(entry)
            if track is not None:
                return track
        return None
    direct = info.get("url")
    if not direct:
        # Some extractors surface the picked format under requested_formats /
        # requested_downloads rather than the top-level `url`.
        picked = info.get("requested_formats") or info.get("requested_downloads")
        if picked:
            direct = picked[0].get("url")
    if not direct:
        return None
    return {
        "ok": True,
        "direct_url": direct,
        "title": info.get("title"),
        "duration": info.get("duration"),
    }


def resolve(url, cookie_file, send_partial=None):
    """Resolve ``url``, giving yt-dlp a private cookie snapshot.

    ``YoutubeDL`` rewrites ``cookiefile`` on close. The operator upload is
    only read; concurrent resolves each get their own temp copy.
    """
    private = None
    try:
        if cookie_file:
            private = _private_cookie_path(cookie_file)
        return _resolve_impl(url, private, send_partial)
    finally:
        if private:
            try:
                os.unlink(private)
            except OSError:
                pass


def _resolve_impl(url, cookie_file, send_partial=None):
    """Resolve ``url`` to a direct, ffmpeg-consumable ``bestaudio`` URL.

    Mirrors the subprocess fallback's ``yt-dlp -f bestaudio -g``: extraction
    (including YouTube's nsig/signature challenge) without the download.
    Handles both a direct watch URL and a search/playlist result — see
    [`_extract_track`].

    THE-932 — per-phase timing instrumentation.

    For a ``ytsearch<N>:`` search URL the resolution splits into two phases so
    each can be measured and attributed separately:

    1. **search_fetch** — ``extract_flat`` call: asks the YouTube search API
       for the top result and returns a flat entry dict (id + title only).
       No nsig challenge, no format selection. Typical cost: the YouTube
       search-API round-trip (~1–3 s on a warm prod host).

    2. **nsig_solve** — second ``extract_info`` call on the concrete watch URL
       (``https://www.youtube.com/watch?v=<id>``). This is where yt-dlp runs
       the deno JS challenge and picks the best audio format. Typical cost on a
       warm preprocessed-player cache: ~1.1 s (PURA-360).

    For a direct watch URL both phases collapse into a single **direct_resolve**
    measurement.

    The resolved ``video_id`` is included in the response so the Rust
    supervisor can hand it to the ``yt-dlp`` subprocess fallback as a direct
    URL instead of re-running the search query from scratch — cutting the
    worst-case fallback from ~25 s down to the single-video resolve floor.

    THE-942 — for a search, the ``video_id`` is *streamed* as a partial reply
    the moment phase 1 (``search_fetch``) resolves it, **before** phase 2
    (``nsig_solve``) runs. ``send_partial`` (when supplied) is called with a
    ``{"ok":true,"partial":true,"video_id":...}`` line. This is the THE-931
    failure mode's escape hatch: if phase 2 then stalls and the Rust caller's
    phase-2 budget fires, it already holds the ``video_id`` and hands the
    subprocess a direct watch URL instead of re-running ``ytsearch1:``. The
    final reply still carries ``video_id`` too, so a non-streaming client (or
    a direct-URL resolve) is unaffected.
    """
    base_opts = {
        "format": "bestaudio",
        "quiet": True,
        "no_warnings": True,
        "noplaylist": True,
        "skip_download": True,
        # THE-931 — bound every outbound socket read (search-API fetch,
        # watch page, player JS, …). Parity with the subprocess fallback's
        # `--socket-timeout 10` (`source/url.rs` SOCKET_TIMEOUT_SECS): without
        # it a stalled YouTube search-API socket held the warm resolver for up
        # to RESOLVE_TIMEOUT before failing. yt-dlp installs no socket
        # timeout by default, so a dead-slow read otherwise blocks until the OS
        # gives up.
        "socket_timeout": 10,
    }
    if cookie_file:
        base_opts["cookiefile"] = cookie_file

    is_search = url.startswith("ytsearch")

    if is_search:
        # --- Phase 1: search_fetch ---
        # Use extract_flat to ask YouTube for the top search result without
        # running the nsig/format-selection machinery. This isolates the
        # search-API network cost from the JS-challenge cost.
        flat_opts = dict(base_opts)
        flat_opts["extract_flat"] = True
        flat_opts["noplaylist"] = False  # allow the search-result "playlist"

        t0 = time.monotonic()
        with yt_dlp.YoutubeDL(flat_opts) as ydl:
            flat_info = ydl.extract_info(url, download=False)
        search_ms = int((time.monotonic() - t0) * 1000)

        # Pull the first entry's video ID.
        entries = (flat_info or {}).get("entries") or []
        video_id = entries[0].get("id") if entries else None
        if not video_id:
            raise RuntimeError("ytsearch returned no entries")

        # THE-942 — stream the video_id as a partial reply *before* phase 2.
        # If nsig_solve then stalls and the caller's phase-2 budget fires, it
        # already holds the video_id and can hand the subprocess a direct
        # watch URL instead of re-running the search.
        if send_partial is not None:
            send_partial(
                {
                    "ok": True,
                    "partial": True,
                    "video_id": video_id,
                    "phase": "search_fetch",
                    "ms": search_ms,
                }
            )

        # --- Phase 2: nsig_solve ---
        watch_url = "https://www.youtube.com/watch?v=%s" % video_id
        t1 = time.monotonic()
        with yt_dlp.YoutubeDL(base_opts) as ydl:
            info = ydl.sanitize_info(ydl.extract_info(watch_url, download=False))
        nsig_ms = int((time.monotonic() - t1) * 1000)

        phases = [
            {"name": "search_fetch", "ms": search_ms},
            {"name": "nsig_solve", "ms": nsig_ms},
        ]
    else:
        video_id = None
        t0 = time.monotonic()
        with yt_dlp.YoutubeDL(base_opts) as ydl:
            info = ydl.sanitize_info(ydl.extract_info(url, download=False))
        direct_ms = int((time.monotonic() - t0) * 1000)
        # Try to capture the video ID from the resolved info for cache/fallback use.
        if info:
            video_id = info.get("id")
        phases = [{"name": "direct_resolve", "ms": direct_ms}]

    track = _extract_track(info)
    if track is None:
        raise RuntimeError("yt-dlp returned no direct media URL")
    track["phases"] = phases
    if video_id:
        track["video_id"] = video_id
    return track


# THE-943 — default prewarm target. Any *available* video warms the
# *preprocessed-player cache* (PURA-360), which is keyed by player `base.js`
# revision and therefore shared across every later resolve — the prewarm video
# itself does not matter beyond resolving successfully. The original pick,
# yt-dlp's canonical test video `BaW_jenozKc`, turned out to be unavailable in
# the live QA capture (2026-06-09), so the boot prewarm silently no-op'd in the
# default config. Switched to `dQw4w9WgXcQ` (Rick Astley — one of the most
# stable, globally-available videos on YouTube; confirmed resolving in that same
# QA run). Override with YT_RESOLVER_PREWARM_URL.
PREWARM_URL = "https://www.youtube.com/watch?v=dQw4w9WgXcQ"

# Set when boot ``_prewarm`` finishes (success, failure, or disabled). A
# ``!play`` that arrives while this is unset is gated: the handler streams
# a ``phase=prewarm`` partial, waits here, then starts the real extract so
# the Rust 15 s resolve budget does not race a busy extractor.
_prewarm_done = threading.Event()

# Ceiling on how long a Play will wait for boot prewarm. Observed boot
# prewarm on Contabo v1.6.5 was ~63 s; this is a backstop, not a target.
_PREWARM_WAIT_SECS = 90


def _prewarm():
    """THE-943 — pay the cold preprocessed-player parse at boot, not on the
    user's first ``!play``.

    The first resolve after boot is cold: deno parses the ~2.7 MB ``base.js``
    before the nsig/signature solve (PURA-360 measured ~2.4 s on a cold cache,
    ~1.1 s warm). Resolving one throwaway video at startup populates the
    per-player-revision preprocessed-player cache, so the first *real* ``!play``
    already hits the warm path.

    Runs on a background thread so the socket server is accepting connections
    immediately. A ``!play`` that races the prewarm is *gated* (see
    ``Handler``): the helper streams ``phase=prewarm`` and waits for this
    thread to finish so the Rust client does not start its 15 s timeout
    against a busy extractor. ``YT_RESOLVER_PREWARM_DISABLE`` skips it (and
    the boot network call), ``YT_RESOLVER_PREWARM_URL`` overrides the target.
    """
    try:
        if os.environ.get("YT_RESOLVER_PREWARM_DISABLE"):
            print(
                "yt-resolver: boot prewarm disabled (YT_RESOLVER_PREWARM_DISABLE)",
                file=sys.stderr,
                flush=True,
            )
            return
        url = os.environ.get("YT_RESOLVER_PREWARM_URL", PREWARM_URL)
        t0 = time.monotonic()
        try:
            resolve(url, None)
            ms = int((time.monotonic() - t0) * 1000)
            print(
                "yt-resolver: boot prewarm resolved %s in %d ms — "
                "preprocessed-player cache warm (THE-943)" % (url, ms),
                file=sys.stderr,
                flush=True,
            )
        except Exception as exc:  # noqa: BLE001 — prewarm is best-effort
            ms = int((time.monotonic() - t0) * 1000)
            print(
                "yt-resolver: boot prewarm failed after %d ms (%s) — "
                "first !play will be cold" % (ms, exc),
                file=sys.stderr,
                flush=True,
            )
    finally:
        _prewarm_done.set()


def dispatch(payload, send_partial=None):
    op = payload.get("op", "resolve")
    if op == "ping":
        return {
            "ok": True,
            "pong": True,
            "yt_dlp_version": _yt_dlp_version(),
            "warming": not _prewarm_done.is_set(),
        }
    if op == "resolve":
        url = payload.get("url")
        if not url:
            return {"ok": False, "error": "request has no url"}
        try:
            return resolve(url, payload.get("cookie_file"), send_partial)
        except Exception as exc:  # noqa: BLE001 — any extractor failure → error reply
            return {"ok": False, "error": str(exc)}
    return {"ok": False, "error": "unknown op %r" % (op,)}


def _gate_for_prewarm(send_partial):
    """If boot ``_prewarm`` is still running, tell the client and wait.

    Streams ``phase=prewarm`` immediately so the Rust side holds its
    resolve budget, waits up to ``_PREWARM_WAIT_SECS``, then streams
    ``phase=prewarm_done`` so the 15 s timeout starts against a free
    (or at least no-longer-prewarming) helper.
    """
    if _prewarm_done.is_set():
        return
    send_partial(
        {
            "ok": True,
            "partial": True,
            "phase": "prewarm",
            "warming": True,
        }
    )
    _prewarm_done.wait(timeout=_PREWARM_WAIT_SECS)
    send_partial(
        {
            "ok": True,
            "partial": True,
            "phase": "prewarm_done",
            "warming": False,
        }
    )


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        # Stop drops the client socket while a resolve is in flight. The
        # write then raises BrokenPipeError; a traceback here is log spam
        # on a shared helper that must keep serving other bots.
        try:
            self._handle_line()
        except BrokenPipeError:
            return

    def _handle_line(self):
        line = self.rfile.readline()
        if not line:
            return

        def send_partial(obj):
            # THE-942 — write one newline-terminated partial line and flush it
            # immediately so the Rust caller can read the streamed video_id
            # while phase 2 (nsig_solve) is still running. Also used for the
            # prewarm gate so Play does not start its 15 s timeout mid-boot.
            self.wfile.write((json.dumps(obj) + "\n").encode())
            self.wfile.flush()

        try:
            payload = json.loads(line)
        except json.JSONDecodeError as exc:
            resp = {"ok": False, "error": "bad json: %s" % (exc,)}
        else:
            if payload.get("op", "resolve") == "resolve":
                _gate_for_prewarm(send_partial)
            resp = dispatch(payload, send_partial)
        self.wfile.write((json.dumps(resp) + "\n").encode())


class Server(socketserver.ThreadingUnixStreamServer):
    # One thread per connection so concurrent !play calls from different
    # music bots are resolved in parallel; a fresh YoutubeDL per request
    # keeps the (cheap) per-call object isolated while the expensive module
    # import stays shared and warm.
    daemon_threads = True
    allow_reuse_address = True


def main():
    if len(sys.argv) != 2:
        print("usage: yt_resolver.py <socket-path>", file=sys.stderr)
        sys.exit(2)
    sock_path = sys.argv[1]
    try:
        os.unlink(sock_path)
    except FileNotFoundError:
        pass
    server = Server(sock_path, Handler)
    print(
        "yt-resolver ready on %s (yt_dlp %s)" % (sock_path, _yt_dlp_version()),
        file=sys.stderr,
        flush=True,
    )
    # THE-943 — warm the preprocessed-player cache off the critical path. The
    # server is already bound, so this never delays accepting connections.
    threading.Thread(target=_prewarm, name="prewarm", daemon=True).start()
    server.serve_forever()


if __name__ == "__main__":
    main()
