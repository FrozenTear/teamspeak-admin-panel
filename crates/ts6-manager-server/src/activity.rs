//! Coalesced activity timestamps: `server_connection.lastSeenAt` and
//! `user.lastLoginAt`.
//!
//! ## Why
//!
//! Before this module every successful dashboard GET spawned an unbounded
//! `UPDATE server_connection SET lastSeenAt = time::now()` and every login
//! ran `UPDATE user MERGE { lastLoginAt: time::now() }` inline. Under load
//! (load-test report §4.4 / §4.9) that meant:
//!
//! - unretried `Transaction write conflict` warnings (36 in the run), because
//!   concurrent dashboard GETs for one server raced on the same row;
//! - one fsync'd commit per request on a store that serialises commits at
//!   ~35–70/s app-wide;
//! - one new SurrealKV version of the hot row per request, so every
//!   `server_connection` range scan (`GET /api/servers`, music-bot lookups)
//!   got steadily slower (3,155 → 1,879 rps after 5,000 dashboard loads).
//!
//! ## What
//!
//! Request handlers call [`ActivityRecorder::record_server_seen`] /
//! [`ActivityRecorder::record_login`], which only touch an in-memory map
//! (latest timestamp per id wins). A background task started by
//! [`ActivityRecorder::spawn_flusher`] writes the pending entries every
//! [`ACTIVITY_FLUSH_INTERVAL`] in **one** transaction. Each row's `UPDATE`
//! carries `WHERE <field> IS NONE OR <field> < $at`, so a row whose stored
//! value is already at least as new is not rewritten (no new version).
//! Ids with no activity since the last flush are not in the map at all.
//!
//! Readers that render these fields from an HTTP handler
//! (`GET /api/servers`, `PATCH /api/servers/{id}`, the admin user list /
//! detail / patch) read through [`ActivityRecorder::server_last_seen`] /
//! [`ActivityRecorder::user_last_login`], so they are exact, not just
//! correct to within the flush interval.
//!
//! An entry is removed from the map only after the transaction that wrote
//! it committed, and only if no newer value arrived meanwhile. A failed
//! flush therefore loses nothing: the entries stay pending and the next
//! tick (or the shutdown flush) retries them.
//!
//! ## Shutdown
//!
//! [`ActivityRecorder::flush`] is `async` and idempotent.
//! [`ActivityRecorder::flush_on_shutdown`] registers it as an
//! `after_drain` hook on [`crate::shutdown::Shutdown`] (`run_serve` does
//! this at boot), so it runs once after in-flight HTTP requests finished
//! and before the process exits, bounded by [`ACTIVITY_SHUTDOWN_FLUSH`].
//!
//! Without it, at most one interval of `lastSeenAt` / `lastLoginAt`
//! bookkeeping is lost on exit; nothing else depends on it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::db::Database;
use crate::db::error::{DbBoundary, classify};
use crate::repos::activity as repo;

/// How often pending activity timestamps are written.
///
/// 30 s because:
/// - the finest bucket either UI renders is "just now" (`< 30 s` on the
///   servers index, `< 45 s` on the admin user list), so a reader that only
///   saw the DB would still land in the right bucket — and the HTTP readers
///   read through the in-memory value anyway;
/// - it caps the bookkeeping writes at two transactions a minute for the
///   whole process, independent of request rate (before: one fsync'd commit
///   per dashboard GET and per login);
/// - a crash loses at most 30 s of "last seen" bookkeeping, which nothing
///   else depends on.
pub const ACTIVITY_FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// Longest the final flush may take during graceful shutdown. It runs as
/// an `after_drain` hook (see [`crate::shutdown`]), in parallel with the
/// other after-drain hooks; a single batched transaction plus the
/// conflict retries below fits well inside it. If it overruns, the hook is
/// abandoned and the pending timestamps are lost (bookkeeping only).
pub const ACTIVITY_SHUTDOWN_FLUSH: Duration = Duration::from_secs(2);

/// Attempts per [`ActivityRecorder::flush`] when the store reports a
/// retryable transaction conflict. Anything still pending after that stays
/// in the map for the next tick.
const FLUSH_CONFLICT_ATTEMPTS: u32 = 3;
const FLUSH_CONFLICT_BACKOFF: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
struct Pending {
    servers: HashMap<i64, DateTime<Utc>>,
    users: HashMap<i64, DateTime<Utc>>,
}

#[derive(Debug, Default)]
struct Inner {
    /// `std::sync::Mutex`: held only for map operations, never across an
    /// `.await`.
    pending: Mutex<Pending>,
    /// Serialises flushes (ticker vs. shutdown) so two batches never race
    /// each other on the same rows.
    flush_lock: tokio::sync::Mutex<()>,
}

/// Process-wide coalescer for activity timestamps. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct ActivityRecorder {
    inner: Arc<Inner>,
}

/// Insert `at` unless the map already holds a value at least as new.
fn bump(map: &mut HashMap<i64, DateTime<Utc>>, id: i64, at: DateTime<Utc>) {
    map.entry(id)
        .and_modify(|cur| {
            if at > *cur {
                *cur = at;
            }
        })
        .or_insert(at);
}

/// The later of two optional timestamps.
fn later(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Drop each written entry unless a newer value arrived while it was being
/// written.
fn forget_written(map: &mut HashMap<i64, DateTime<Utc>>, written: &[(i64, DateTime<Utc>)]) {
    for (id, at) in written {
        if map.get(id) == Some(at) {
            map.remove(id);
        }
    }
}

impl ActivityRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        // A poisoned lock only means a panic elsewhere while holding it;
        // the maps are still structurally valid.
        self.inner.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A successful dashboard fetch for server connection `id` (was
    /// `server_connections::touch_last_seen`).
    pub fn record_server_seen(&self, id: i64) {
        self.record_server_seen_at(id, Utc::now());
    }

    pub fn record_server_seen_at(&self, id: i64, at: DateTime<Utc>) {
        bump(&mut self.lock().servers, id, at);
    }

    /// A successful login for user `id` (was `users::mark_login`).
    pub fn record_login(&self, id: i64) {
        self.record_login_at(id, Utc::now());
    }

    pub fn record_login_at(&self, id: i64, at: DateTime<Utc>) {
        bump(&mut self.lock().users, id, at);
    }

    /// `stored` (the value read from the DB) or the unflushed value for
    /// server `id`, whichever is later.
    pub fn server_last_seen(
        &self,
        id: i64,
        stored: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        later(stored, self.lock().servers.get(&id).copied())
    }

    /// `stored` or the unflushed login for user `id`, whichever is later.
    pub fn user_last_login(&self, id: i64, stored: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        later(stored, self.lock().users.get(&id).copied())
    }

    /// Number of ids waiting to be written (servers + users).
    #[cfg(test)]
    pub fn pending_len(&self) -> usize {
        let p = self.lock();
        p.servers.len() + p.users.len()
    }

    /// Write every pending timestamp in one transaction. Returns the number
    /// of entries written. On failure the entries stay pending (and are
    /// retried by the next call); the error is logged, not returned, so the
    /// shutdown path can call this without handling a `Result`.
    pub async fn flush(&self, db: &Database) -> usize {
        let _serial = self.inner.flush_lock.lock().await;
        let (servers, users): (Vec<_>, Vec<_>) = {
            let p = self.lock();
            (
                p.servers.iter().map(|(k, v)| (*k, *v)).collect(),
                p.users.iter().map(|(k, v)| (*k, *v)).collect(),
            )
        };
        if servers.is_empty() && users.is_empty() {
            return 0;
        }

        let mut attempt = 1;
        loop {
            match repo::write_batch(db, &servers, &users).await {
                Ok(()) => break,
                Err(e)
                    if attempt < FLUSH_CONFLICT_ATTEMPTS
                        && classify(&e) == DbBoundary::TransactionConflict =>
                {
                    attempt += 1;
                    tokio::time::sleep(FLUSH_CONFLICT_BACKOFF * attempt).await;
                }
                Err(e) => {
                    tracing::warn!(
                        err = %e,
                        servers = servers.len(),
                        users = users.len(),
                        attempt,
                        "activity flush failed; entries stay pending for the next flush"
                    );
                    return 0;
                }
            }
        }

        let mut p = self.lock();
        forget_written(&mut p.servers, &servers);
        forget_written(&mut p.users, &users);
        servers.len() + users.len()
    }

    /// Start the periodic flusher. The task runs for the life of the
    /// runtime; the final flush on shutdown is the caller's job (see the
    /// module docs).
    pub fn spawn_flusher(&self, db: Arc<Database>) -> tokio::task::JoinHandle<()> {
        self.spawn_flusher_every(db, ACTIVITY_FLUSH_INTERVAL)
    }

    /// Register the final flush on `shutdown` as an after-drain hook, so
    /// the timestamps recorded by the last in-flight requests are written
    /// before the process exits. Without it a restart drops up to
    /// [`ACTIVITY_FLUSH_INTERVAL`] of `lastSeenAt` / `lastLoginAt` updates.
    pub fn flush_on_shutdown(&self, shutdown: &crate::shutdown::Shutdown, db: Arc<Database>) {
        let this = self.clone();
        shutdown.after_drain(
            "activity-flush",
            ACTIVITY_SHUTDOWN_FLUSH,
            move || async move {
                let written = this.flush(&db).await;
                tracing::info!(written, "activity timestamps flushed on shutdown");
            },
        );
    }

    fn spawn_flusher_every(
        &self,
        db: Arc<Database>,
        every: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick fires immediately; nothing is pending at boot.
            tick.tick().await;
            loop {
                tick.tick().await;
                this.flush(&db).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{connect_in_memory, migrations};
    use crate::repos::{server_connections, users};
    use chrono::Duration as ChronoDuration;

    async fn db() -> Arc<Database> {
        let db = connect_in_memory().await.unwrap();
        migrations::run(&db).await.unwrap();
        db
    }

    async fn seed_server(db: &Database) -> i64 {
        server_connections::insert(
            db,
            server_connections::NewServerConnection {
                name: "fx".into(),
                host: "127.0.0.1".into(),
                webqueryPort: 10080,
                apiKey: "sealed".into(),
                useHttps: false,
                sshPort: 10022,
                sshUsername: None,
                sshPassword: None,
                queryBotChannel: None,
                queryBotNickname: None,
                sshBotNickname: None,
                enabled: true,
                controlPath: None,
                sshAuthMethod: None,
                sshPrivateKey: None,
                sshKeyAgentSocket: None,
                sshHostKeyFingerprint: None,
            },
        )
        .await
        .unwrap()
        .id
    }

    async fn seed_user(db: &Database, name: &str) -> i64 {
        users::insert(
            db,
            users::NewUser {
                username: name.into(),
                passwordHash: "$argon2id$v=19$m=19456,t=2,p=1$pseudo$pseudo".into(),
                displayName: name.into(),
                role: "admin".into(),
                enabled: true,
            },
        )
        .await
        .unwrap()
        .id
    }

    async fn stored_seen(db: &Database, id: i64) -> Option<DateTime<Utc>> {
        server_connections::find_by_id(db, id)
            .await
            .unwrap()
            .unwrap()
            .lastSeenAt
    }

    async fn stored_login(db: &Database, id: i64) -> Option<DateTime<Utc>> {
        users::find_by_id(db, id)
            .await
            .unwrap()
            .unwrap()
            .lastLoginAt
    }

    #[test]
    fn record_keeps_the_latest_timestamp() {
        let rec = ActivityRecorder::new();
        let t0 = Utc::now();
        let t1 = t0 + ChronoDuration::seconds(5);
        rec.record_server_seen_at(1, t1);
        rec.record_server_seen_at(1, t0); // older, out of order: ignored
        rec.record_server_seen_at(1, t0);
        assert_eq!(rec.server_last_seen(1, None), Some(t1));
        assert_eq!(rec.pending_len(), 1, "many records for one id coalesce");

        rec.record_login_at(7, t0);
        rec.record_login_at(7, t1);
        assert_eq!(rec.user_last_login(7, None), Some(t1));
        assert_eq!(rec.pending_len(), 2);
    }

    #[test]
    fn read_through_prefers_the_later_value() {
        let rec = ActivityRecorder::new();
        let t0 = Utc::now();
        let t1 = t0 + ChronoDuration::seconds(5);
        assert_eq!(
            rec.server_last_seen(1, Some(t0)),
            Some(t0),
            "nothing pending"
        );
        rec.record_server_seen_at(1, t1);
        assert_eq!(rec.server_last_seen(1, Some(t0)), Some(t1));
        assert_eq!(rec.server_last_seen(1, None), Some(t1));
        // A stored value newer than the pending one wins.
        let t2 = t1 + ChronoDuration::seconds(5);
        assert_eq!(rec.server_last_seen(1, Some(t2)), Some(t2));
        // Other ids and the other table are unaffected.
        assert_eq!(rec.server_last_seen(2, None), None);
        assert_eq!(rec.user_last_login(1, None), None);
    }

    #[tokio::test]
    async fn flush_writes_both_tables_and_clears_pending() {
        let db = db().await;
        let sid = seed_server(&db).await;
        let uid = seed_user(&db, "alice").await;
        let rec = ActivityRecorder::new();
        assert_eq!(rec.flush(&db).await, 0, "empty flush is a no-op");

        let t = Utc::now();
        for i in 0..50 {
            rec.record_server_seen_at(sid, t - ChronoDuration::milliseconds(50 - i));
        }
        rec.record_server_seen_at(sid, t);
        rec.record_login_at(uid, t);

        // Nothing hits the DB until the flush.
        assert_eq!(stored_seen(&db, sid).await, None);
        assert_eq!(stored_login(&db, uid).await, None);

        assert_eq!(rec.flush(&db).await, 2);
        assert_eq!(rec.pending_len(), 0);
        assert_eq!(stored_seen(&db, sid).await, Some(t));
        assert_eq!(stored_login(&db, uid).await, Some(t));
    }

    #[tokio::test]
    async fn flush_never_moves_a_stored_timestamp_backwards() {
        let db = db().await;
        let sid = seed_server(&db).await;
        let uid = seed_user(&db, "bob").await;
        let rec = ActivityRecorder::new();
        let newer = Utc::now();
        let older = newer - ChronoDuration::seconds(60);

        rec.record_server_seen_at(sid, newer);
        rec.record_login_at(uid, newer);
        rec.flush(&db).await;

        // An older value (e.g. a straggler from another process) must not
        // rewrite the row.
        rec.record_server_seen_at(sid, older);
        rec.record_login_at(uid, older);
        rec.flush(&db).await;
        assert_eq!(stored_seen(&db, sid).await, Some(newer));
        assert_eq!(stored_login(&db, uid).await, Some(newer));
        assert_eq!(rec.pending_len(), 0, "skipped rows still leave the map");
    }

    #[tokio::test]
    async fn flush_tolerates_rows_deleted_since_recording() {
        let db = db().await;
        let gone = seed_server(&db).await;
        let kept = seed_server(&db).await;
        let gone_user = seed_user(&db, "carol").await;
        let rec = ActivityRecorder::new();
        let t = Utc::now();
        rec.record_server_seen_at(gone, t);
        rec.record_server_seen_at(kept, t);
        rec.record_login_at(gone_user, t);
        server_connections::delete(&db, gone).await.unwrap();
        users::delete(&db, gone_user).await.unwrap();

        assert_eq!(rec.flush(&db).await, 3);
        assert_eq!(stored_seen(&db, kept).await, Some(t));
        assert!(
            server_connections::find_by_id(&db, gone)
                .await
                .unwrap()
                .is_none(),
            "the flush must not resurrect a deleted server row"
        );
        assert!(users::find_by_id(&db, gone_user).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn value_recorded_during_a_flush_is_kept_for_the_next_one() {
        let rec = ActivityRecorder::new();
        let t0 = Utc::now();
        let t1 = t0 + ChronoDuration::seconds(1);
        rec.record_server_seen_at(1, t0);
        // Simulate: the flush snapshot took t0, then t1 arrived before the
        // commit returned.
        rec.record_server_seen_at(1, t1);
        forget_written(&mut rec.lock().servers, &[(1, t0)]);
        assert_eq!(rec.server_last_seen(1, None), Some(t1));
        forget_written(&mut rec.lock().servers, &[(1, t1)]);
        assert_eq!(rec.pending_len(), 0);
    }

    /// The shutdown wiring: a dashboard load and a login that are still in
    /// flight when SIGTERM lands are recorded, the HTTP drain lets them
    /// finish, and the after-drain hook writes both timestamps before
    /// `Shutdown::run` returns, long before the 30 s ticker would have.
    #[tokio::test]
    async fn shutdown_flushes_pending_last_seen_and_last_login() {
        use crate::shutdown::{Budget, Shutdown};
        use axum::{Router, routing::get};
        use std::future::IntoFuture;

        let db = db().await;
        let sid = seed_server(&db).await;
        let uid = seed_user(&db, "dave").await;
        let rec = ActivityRecorder::new();
        // The production ticker: its first write is 30 s out, so anything
        // in the DB after shutdown came from the shutdown hook.
        let ticker = rec.spawn_flusher(db.clone());

        let shutdown = Shutdown::with_budget(Budget {
            http_drain: Duration::from_secs(2),
            total: Duration::from_secs(5),
            // The watchdog must never fire inside the test binary.
            hard_exit: Duration::from_secs(3600),
        });
        rec.flush_on_shutdown(&shutdown, db.clone());

        // The handler says when it is running, so the signal lands while
        // the request is in flight (not after a fixed sleep, which a slow
        // host can lose to the listener closing).
        let started = Arc::new(tokio::sync::Notify::new());
        let (r, st) = (rec.clone(), started.clone());
        let app = Router::new().route(
            "/dashboard-and-login",
            get(move || {
                let (r, st) = (r.clone(), st.clone());
                async move {
                    st.notify_one();
                    // Still running when the signal arrives.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    r.record_server_seen(sid);
                    r.record_login(uid);
                    "ok"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.token().cancelled_owned())
            .into_future();
        let s = shutdown.clone();
        let run = tokio::spawn(async move { s.run(serve).await });

        let before = Utc::now();
        let request = tokio::spawn(async move {
            reqwest::get(format!("http://{addr}/dashboard-and-login"))
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        });
        started.notified().await;
        shutdown.trigger();
        assert_eq!(request.await.unwrap(), "ok");
        let outcomes = run.await.unwrap().unwrap();

        let hook = outcomes
            .iter()
            .find(|o| o.name == "activity-flush")
            .expect("activity-flush hook ran");
        assert!(hook.finished, "flush hook overran its timeout");
        assert_eq!(rec.pending_len(), 0, "nothing left pending after shutdown");
        let seen = stored_seen(&db, sid).await.expect("lastSeenAt flushed");
        let login = stored_login(&db, uid).await.expect("lastLoginAt flushed");
        assert!(seen >= before && login >= before);
        ticker.abort();
    }

    #[tokio::test]
    async fn flusher_task_writes_on_the_interval() {
        let db = db().await;
        let sid = seed_server(&db).await;
        let rec = ActivityRecorder::new();
        let handle = rec.spawn_flusher_every(db.clone(), Duration::from_millis(200));
        let t = Utc::now();
        rec.record_server_seen_at(sid, t);
        assert_eq!(
            stored_seen(&db, sid).await,
            None,
            "not before the first tick"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while stored_seen(&db, sid).await.is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "flusher never wrote"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(stored_seen(&db, sid).await, Some(t));
        handle.abort();
    }
}
