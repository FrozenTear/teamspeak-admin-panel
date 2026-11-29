//! Graceful shutdown: SIGTERM / SIGINT handling and a hook registry.
//!
//! Before this, `axum::serve` ran without a shutdown signal. SIGTERM (the
//! `podman stop` default) killed the process outright: in-flight requests
//! were cut, music-bot TeamSpeak clients were never disconnected (ghosts,
//! then `ClientTooManyClones` and antiflood bans on the next boot), and the
//! yt-dlp resolver child was orphaned. As the container's PID 1 the server
//! even ignored SIGTERM, so podman waited out its 10 s stop timeout and
//! then SIGKILLed it.
//!
//! # Sequence
//!
//! On the first SIGTERM / SIGINT / SIGHUP (or [`Shutdown::trigger`]):
//!
//! 1. [`Shutdown::token`] is cancelled. Axum stops accepting connections
//!    and drains in-flight requests (bounded by [`Budget::http_drain`]).
//!    Background tasks may select on the token to stop early.
//! 2. **At the same time**, every [`Shutdown::on_signal`] hook starts.
//!    These are the slow, independent ones: music-bot and summon-client
//!    disconnects.
//! 3. Once HTTP has drained (or its drain timed out), every
//!    [`Shutdown::after_drain`] hook runs. Use this stage for anything that
//!    must see the effects of the last requests: flushing an in-memory
//!    write buffer to the database, for example.
//! 4. [`Shutdown::run`] returns and `main` exits.
//!
//! Hooks in one stage run in parallel; each has its own timeout. The whole
//! sequence is bounded by [`Budget::total`] (8 s by default), and a
//! watchdog thread exits the process at [`Budget::hard_exit`] (9.5 s) if
//! something (a blocking task holding the runtime open) still hangs, so
//! the process always leaves before podman's 10 s SIGKILL. A second signal
//! exits at once.
//!
//! # Registering a hook
//!
//! ```ignore
//! // In `run_serve`, before `shutdown.run(..)`:
//! let db = database.clone();
//! let activity = state.activity.clone();
//! shutdown.after_drain("activity-flush", Duration::from_secs(2), move || async move {
//!     activity.flush(&db).await;
//! });
//! // (`ActivityRecorder::flush_on_shutdown` is exactly this.)
//! ```
//!
//! The closure runs once, on shutdown, and is dropped unrun if the process
//! exits another way. A hook that runs past its timeout is abandoned (its
//! future is dropped) and logged; the others are not held up.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

/// When a hook runs. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Starts the moment the signal arrives, alongside the HTTP drain.
    OnSignal,
    /// Starts once the HTTP drain has finished or timed out.
    AfterDrain,
}

/// Time limits for the whole sequence. [`Budget::default`] fits inside
/// podman's 10 s default stop timeout.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Longest wait for in-flight HTTP requests after the signal.
    pub http_drain: Duration,
    /// [`Shutdown::run`] returns after this long whatever is still running.
    pub total: Duration,
    /// The watchdog exits the process this long after the signal.
    pub hard_exit: Duration,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            http_drain: Duration::from_secs(3),
            total: Duration::from_secs(8),
            hard_exit: Duration::from_millis(9_500),
        }
    }
}

type HookFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type HookFn = Box<dyn FnOnce() -> HookFuture + Send>;

struct Hook {
    name: &'static str,
    stage: Stage,
    timeout: Duration,
    run: HookFn,
}

struct Inner {
    token: CancellationToken,
    hooks: Mutex<Vec<Hook>>,
    budget: Budget,
}

/// Cheap to clone; every clone shares one token and one hook list.
#[derive(Clone)]
pub struct Shutdown {
    inner: Arc<Inner>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

/// How one hook ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutcome {
    pub name: &'static str,
    pub stage: Stage,
    /// `false` when it ran past its timeout and was abandoned.
    pub finished: bool,
    pub elapsed: Duration,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::with_budget(Budget::default())
    }

    pub fn with_budget(budget: Budget) -> Self {
        Self {
            inner: Arc::new(Inner {
                token: CancellationToken::new(),
                hooks: Mutex::new(Vec::new()),
                budget,
            }),
        }
    }

    /// Cancelled when shutdown begins. Clone it into background tasks
    /// that should stop on their own (`token.cancelled().await`).
    pub fn token(&self) -> CancellationToken {
        self.inner.token.clone()
    }

    /// Begin shutdown, as a signal would.
    pub fn trigger(&self) {
        self.inner.token.cancel();
    }

    pub fn is_triggered(&self) -> bool {
        self.inner.token.is_cancelled()
    }

    /// Register `hook` to start the moment the signal arrives, alongside
    /// the HTTP drain. Bounded by `timeout`.
    pub fn on_signal<F, Fut>(&self, name: &'static str, timeout: Duration, hook: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.register(name, Stage::OnSignal, timeout, hook);
    }

    /// Register `hook` to run after in-flight HTTP requests have finished
    /// (or the drain timed out). Bounded by `timeout`. This is the stage
    /// for flushing buffered writes.
    pub fn after_drain<F, Fut>(&self, name: &'static str, timeout: Duration, hook: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.register(name, Stage::AfterDrain, timeout, hook);
    }

    fn register<F, Fut>(&self, name: &'static str, stage: Stage, timeout: Duration, hook: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if self.is_triggered() {
            tracing::warn!(
                hook = name,
                "shutdown hook registered after shutdown began; it may not run"
            );
        }
        self.lock_hooks().push(Hook {
            name,
            stage,
            timeout,
            run: Box::new(move || Box::pin(hook())),
        });
    }

    fn lock_hooks(&self) -> std::sync::MutexGuard<'_, Vec<Hook>> {
        self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take and run every hook of `stage` in parallel, each bounded by its
    /// own timeout.
    async fn run_stage(&self, stage: Stage) -> Vec<HookOutcome> {
        let hooks: Vec<Hook> = {
            let mut all = self.lock_hooks();
            let (now, later): (Vec<Hook>, Vec<Hook>) = std::mem::take(&mut *all)
                .into_iter()
                .partition(|h| h.stage == stage);
            *all = later;
            now
        };
        let runs = hooks.into_iter().map(|hook| async move {
            let started = Instant::now();
            let finished = tokio::time::timeout(hook.timeout, (hook.run)())
                .await
                .is_ok();
            let elapsed = started.elapsed();
            if finished {
                tracing::info!(hook = hook.name, ?stage, ?elapsed, "shutdown hook done");
            } else {
                tracing::warn!(
                    hook = hook.name,
                    ?stage,
                    timeout = ?hook.timeout,
                    "shutdown hook timed out — abandoned"
                );
            }
            HookOutcome {
                name: hook.name,
                stage,
                finished,
                elapsed,
            }
        });
        futures::future::join_all(runs).await
    }

    /// Drive `serve` (an axum server wired with
    /// `.with_graceful_shutdown(shutdown.token().cancelled_owned())`) until
    /// shutdown, then run the sequence in the module docs. Returns early
    /// with the server's error if it fails before any signal.
    pub async fn run<F>(&self, serve: F) -> anyhow::Result<Vec<HookOutcome>>
    where
        F: Future<Output = std::io::Result<()>> + Send + 'static,
    {
        let mut serve = tokio::spawn(serve);
        // `biased`: after a signal the server can finish at once, so both
        // arms may be ready; the signal decides. A server error after the
        // signal is logged, never a reason to skip the hooks.
        tokio::select! {
            biased;
            _ = self.inner.token.cancelled() => {}
            res = &mut serve => {
                if !self.is_triggered() {
                    res??;
                }
                // The server stopped on its own; still run the hooks.
                self.trigger();
            }
        }
        let budget = self.inner.budget;
        let started = Instant::now();
        spawn_watchdog(budget.hard_exit);
        tracing::info!(?budget, "shutting down");

        let this = self.clone();
        let on_signal = tokio::spawn(async move { this.run_stage(Stage::OnSignal).await });

        let sequence = async {
            if !serve.is_finished() {
                match tokio::time::timeout(budget.http_drain, &mut serve).await {
                    Ok(_) => tracing::info!(elapsed = ?started.elapsed(), "HTTP drained"),
                    Err(_) => {
                        tracing::warn!(
                            drain = ?budget.http_drain,
                            "HTTP requests still open after the drain timeout — dropping them"
                        );
                        serve.abort();
                    }
                }
            }
            let mut outcomes = self.run_stage(Stage::AfterDrain).await;
            if let Ok(first) = on_signal.await {
                outcomes.splice(0..0, first);
            }
            outcomes
        };
        let outcomes = match tokio::time::timeout(budget.total, sequence).await {
            Ok(outcomes) => outcomes,
            Err(_) => {
                tracing::warn!(total = ?budget.total, "shutdown budget spent — exiting anyway");
                Vec::new()
            }
        };
        tracing::info!(elapsed = ?started.elapsed(), "shutdown complete");
        Ok(outcomes)
    }
}

/// Exit the process `after` from now, from a plain thread, in case the
/// runtime cannot finish (a blocking task that never returns keeps
/// `#[tokio::main]` from exiting). Well before podman's SIGKILL.
fn spawn_watchdog(after: Duration) {
    let spawned = std::thread::Builder::new()
        .name("shutdown-watchdog".into())
        .spawn(move || {
            std::thread::sleep(after);
            tracing::error!(?after, "shutdown did not finish — forcing exit");
            std::process::exit(1);
        });
    if let Err(err) = spawned {
        tracing::warn!(%err, "could not start the shutdown watchdog");
    }
}

/// Trigger `shutdown` on the first SIGTERM, SIGINT or SIGHUP; exit at once
/// on a second one. The handlers are installed before this returns, so a
/// signal that arrives during boot is not lost.
pub fn listen_for_signals(shutdown: Shutdown) -> anyhow::Result<()> {
    use anyhow::Context;
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    let mut int = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
    let mut hup = signal(SignalKind::hangup()).context("install SIGHUP handler")?;
    tokio::spawn(async move {
        let mut next = async || -> &'static str {
            tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = int.recv() => "SIGINT",
                _ = hup.recv() => "SIGHUP",
            }
        };
        let name = next().await;
        tracing::info!(signal = name, "shutdown requested");
        shutdown.trigger();
        let name = next().await;
        tracing::warn!(signal = name, "second signal — exiting now");
        std::process::exit(130);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn quick() -> Budget {
        Budget {
            http_drain: Duration::from_millis(300),
            total: Duration::from_secs(3),
            // The watchdog must never fire inside the test binary.
            hard_exit: Duration::from_secs(3600),
        }
    }

    /// A fake server: finishes `drain` after the token is cancelled.
    async fn fake_serve(token: CancellationToken, drain: Duration) -> std::io::Result<()> {
        token.cancelled().await;
        tokio::time::sleep(drain).await;
        Ok(())
    }

    #[tokio::test]
    async fn on_signal_hooks_start_with_the_drain_and_after_drain_hooks_follow_it() {
        let shutdown = Shutdown::with_budget(quick());
        let order = Arc::new(Mutex::new(Vec::new()));
        let log = |order: &Arc<Mutex<Vec<&'static str>>>, what| {
            order.lock().unwrap().push(what);
        };
        let (o1, o2) = (order.clone(), order.clone());
        shutdown.on_signal("music", Duration::from_secs(1), move || async move {
            log(&o1, "music");
        });
        shutdown.after_drain("flush", Duration::from_secs(1), move || async move {
            log(&o2, "flush");
        });
        let o3 = order.clone();
        let token = shutdown.token();
        let serve = async move {
            token.cancelled().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            o3.lock().unwrap().push("drained");
            Ok(())
        };
        let s = shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            s.trigger();
        });
        let outcomes = shutdown.run(serve).await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["music", "drained", "flush"]);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|o| o.finished));
    }

    #[tokio::test]
    async fn a_hanging_hook_is_abandoned_after_its_timeout_and_others_still_run() {
        let shutdown = Shutdown::with_budget(quick());
        let ran = Arc::new(AtomicUsize::new(0));
        shutdown.after_drain("stuck", Duration::from_millis(100), || {
            std::future::pending()
        });
        let r = ran.clone();
        shutdown.after_drain("ok", Duration::from_secs(1), move || async move {
            r.fetch_add(1, Ordering::SeqCst);
        });
        shutdown.trigger();
        let started = Instant::now();
        let outcomes = shutdown
            .run(fake_serve(shutdown.token(), Duration::ZERO))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(600));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        let stuck = outcomes.iter().find(|o| o.name == "stuck").unwrap();
        assert!(!stuck.finished);
        assert!(outcomes.iter().find(|o| o.name == "ok").unwrap().finished);
    }

    #[tokio::test]
    async fn a_slow_drain_is_cut_off_and_after_drain_hooks_still_run() {
        let shutdown = Shutdown::with_budget(quick());
        let flushed = Arc::new(AtomicUsize::new(0));
        let f = flushed.clone();
        shutdown.after_drain("flush", Duration::from_secs(1), move || async move {
            f.fetch_add(1, Ordering::SeqCst);
        });
        shutdown.trigger();
        let started = Instant::now();
        shutdown
            .run(fake_serve(shutdown.token(), Duration::from_secs(60)))
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert_eq!(flushed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_total_budget_bounds_the_whole_sequence() {
        let shutdown = Shutdown::with_budget(Budget {
            total: Duration::from_millis(400),
            ..quick()
        });
        shutdown.on_signal("slow", Duration::from_secs(30), std::future::pending);
        shutdown.trigger();
        let started = Instant::now();
        shutdown
            .run(fake_serve(shutdown.token(), Duration::ZERO))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_server_error_before_any_signal_is_returned() {
        let shutdown = Shutdown::with_budget(quick());
        let err = shutdown
            .run(async { Err(std::io::Error::other("bind lost")) })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("bind lost"));
    }

    /// End to end with a real axum server: a request in flight when the
    /// signal lands still gets its response, and new connections are
    /// refused afterwards.
    #[tokio::test]
    async fn axum_finishes_in_flight_requests_before_after_drain_hooks() {
        use axum::{Router, routing::get};
        let shutdown = Shutdown::with_budget(Budget {
            http_drain: Duration::from_secs(2),
            ..quick()
        });
        let flushed_after = Arc::new(Mutex::new(None));
        let served = Arc::new(Mutex::new(None));
        let (f, s) = (flushed_after.clone(), served.clone());
        shutdown.after_drain("flush", Duration::from_secs(1), move || async move {
            *f.lock().unwrap() = Some(Instant::now());
        });
        // The handler says when it is running, so the signal lands while the
        // request is in flight rather than after a fixed sleep (a slow host
        // may not have connected yet, and the closed listener refuses it).
        let started = Arc::new(tokio::sync::Notify::new());
        let st = started.clone();
        let app = Router::new().route(
            "/slow",
            get(move || {
                let (s, st) = (s.clone(), st.clone());
                async move {
                    st.notify_one();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    *s.lock().unwrap() = Some(Instant::now());
                    "done"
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

        let request = tokio::spawn(async move {
            reqwest::get(format!("http://{addr}/slow"))
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        });
        started.notified().await;
        shutdown.trigger();
        assert_eq!(request.await.unwrap(), "done");
        run.await.unwrap().unwrap();
        let (served, flushed) = (
            served.lock().unwrap().unwrap(),
            flushed_after.lock().unwrap().unwrap(),
        );
        assert!(
            flushed >= served,
            "flush ran before the in-flight request finished"
        );
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "still accepting"
        );
    }

    use std::future::IntoFuture;
}
