//! Exponential reconnect backoff — PURA-118 WS-1.
//!
//! Pure logic, no I/O. Decoupled from the bot actor so the unit tests can
//! assert the sequence without spinning a tokio runtime.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BackoffConfig {
    /// First sleep on the first failure. Default `1 s`.
    pub initial: Duration,
    /// Cap. Default `60 s`.
    pub max: Duration,
    /// Per-attempt growth factor. Default `2.0`.
    pub multiplier: f64,
    /// Maximum number of retry attempts before giving up and entering
    /// `Disconnected` permanently. `None` = retry forever. Default
    /// `None`.
    pub max_attempts: Option<u32>,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(60),
            multiplier: 2.0,
            max_attempts: None,
        }
    }
}

/// Stateful backoff iterator. Each call to `next_delay()` returns the
/// sleep duration for the next attempt and bumps the internal counter.
#[derive(Debug, Clone)]
pub struct ExponentialBackoff {
    config: BackoffConfig,
    attempt: u32,
}

impl ExponentialBackoff {
    pub fn new(config: BackoffConfig) -> Self {
        Self { config, attempt: 0 }
    }

    /// Reset the counter — call after a successful connect.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// How many failed attempts have we recorded so far.
    pub fn attempts(&self) -> u32 {
        self.attempt
    }

    /// Returns `Some(duration)` for the next sleep, or `None` if the
    /// configured `max_attempts` has been reached. Caller is expected to
    /// emit a `BotEvent::Error` and stop retrying when `None` comes back.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if let Some(max) = self.config.max_attempts
            && self.attempt >= max
        {
            return None;
        }
        // attempt 0 → initial; attempt 1 → initial * mult; clamp to max.
        let scale = self.config.multiplier.powi(self.attempt as i32);
        let secs = self.config.initial.as_secs_f64() * scale;
        let secs = secs.min(self.config.max.as_secs_f64());
        self.attempt = self.attempt.saturating_add(1);
        Some(Duration::from_secs_f64(secs))
    }
}

/// A handshake the server refused for a reason that retrying soon only
/// makes worse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `ClientTooManyClones`: the identity is still connected, usually a
    /// ghost of our own previous process that has not timed out yet.
    TooManyClones,
    /// `ConnectFailedBanned`, `BanFlooding`, `ClientIsFlooding`: the
    /// server's antiflood blocks this host. Every attempt adds points and
    /// keeps the block alive, for every client on this host.
    Flood,
}

impl Refusal {
    /// The refusal under `err`, if any. Looks through the whole `anyhow`
    /// chain for the server's error code, then falls back to the code's
    /// name in the message for an error that lost its type on the way.
    pub fn classify(err: &anyhow::Error) -> Option<Self> {
        use tsclientlib::TsError;
        for cause in err.chain() {
            if let Some(tsclientlib::Error::ConnectTs(code)) =
                cause.downcast_ref::<tsclientlib::Error>()
            {
                return match code {
                    TsError::ClientTooManyClonesConnected => Some(Self::TooManyClones),
                    TsError::ConnectFailedBanned
                    | TsError::BanFlooding
                    | TsError::ClientIsFlooding => Some(Self::Flood),
                    _ => None,
                };
            }
        }
        let text = format!("{err:#}");
        if text.contains("ClientTooManyClones") {
            Some(Self::TooManyClones)
        } else if ["ConnectFailedBanned", "BanFlooding", "ClientIsFlooding"]
            .iter()
            .any(|code| text.contains(code))
        {
            Some(Self::Flood)
        } else {
            None
        }
    }

    /// First wait after this refusal. A ghost needs the server's client
    /// timeout to go; an antiflood block needs its points to decay (the
    /// summon path holds every connect back for 120 s on the same signal).
    fn floor(self) -> Duration {
        match self {
            Self::TooManyClones => Duration::from_secs(5),
            Self::Flood => Duration::from_secs(30),
        }
    }

    fn cap(self) -> Duration {
        match self {
            Self::TooManyClones => Duration::from_secs(180),
            Self::Flood => Duration::from_secs(300),
        }
    }

    /// Wait before the next attempt after `refusals` consecutive refusals
    /// (1 for the first). The refusal's floor doubles per refusal up to its
    /// cap, never below `normal` (the ordinary backoff's delay), and then
    /// gets "equal jitter": a uniform pick in `[d/2, d]` from `jitter` in
    /// `[0, 1)`. Without jitter, several bots refused together retry
    /// together and trip the antiflood again.
    pub fn delay(self, refusals: u32, normal: Duration, jitter: f64) -> Duration {
        let exp = refusals.saturating_sub(1).min(16) as i32;
        let grown = self.floor().as_secs_f64() * 2f64.powi(exp);
        let base = grown
            .min(self.cap().as_secs_f64())
            .max(normal.as_secs_f64());
        let jitter = jitter.clamp(0.0, 1.0);
        Duration::from_secs_f64(base / 2.0 + base / 2.0 * jitter)
    }
}

/// A uniform pick in `[0, 1)` for [`Refusal::delay`]. `RandomState` is
/// seeded per process and stepped per call, which is enough to spread
/// retries apart without a `rand` dependency.
pub fn jitter_unit() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
    );
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(code: tsclientlib::TsError) -> anyhow::Error {
        anyhow::Error::new(tsclientlib::Error::ConnectTs(code))
            .context("stream error during handshake")
            .context("handshake driver")
    }

    #[test]
    fn classify_finds_the_server_code_in_the_chain() {
        use tsclientlib::TsError;
        assert_eq!(
            Refusal::classify(&refused(TsError::ClientTooManyClonesConnected)),
            Some(Refusal::TooManyClones)
        );
        for code in [
            TsError::ConnectFailedBanned,
            TsError::BanFlooding,
            TsError::ClientIsFlooding,
        ] {
            assert_eq!(Refusal::classify(&refused(code)), Some(Refusal::Flood));
        }
        assert_eq!(
            Refusal::classify(&refused(TsError::ChannelMaxclientsReached)),
            None
        );
        assert_eq!(
            Refusal::classify(&anyhow::anyhow!("handshake timed out")),
            None
        );
    }

    #[test]
    fn classify_falls_back_to_the_code_name_in_text() {
        let err = anyhow::anyhow!(
            "stream error during handshake: Server refused connection: ClientTooManyClones"
        );
        assert_eq!(Refusal::classify(&err), Some(Refusal::TooManyClones));
        let err = anyhow::anyhow!("Server refused connection: ConnectFailedBanned");
        assert_eq!(Refusal::classify(&err), Some(Refusal::Flood));
    }

    #[test]
    fn refusal_delay_grows_from_its_floor_to_its_cap() {
        let full = |kind: Refusal, n| kind.delay(n, Duration::ZERO, 1.0).as_secs();
        let clones: Vec<u64> = (1..=8).map(|n| full(Refusal::TooManyClones, n)).collect();
        assert_eq!(clones, vec![5, 10, 20, 40, 80, 160, 180, 180]);
        let flood: Vec<u64> = (1..=6).map(|n| full(Refusal::Flood, n)).collect();
        assert_eq!(flood, vec![30, 60, 120, 240, 300, 300]);
    }

    #[test]
    fn refusal_delay_is_jittered_between_half_and_full() {
        let lo = Refusal::Flood.delay(1, Duration::ZERO, 0.0);
        let hi = Refusal::Flood.delay(1, Duration::ZERO, 0.999_999);
        assert_eq!(lo, Duration::from_secs(15));
        assert!(hi > Duration::from_millis(29_990) && hi <= Duration::from_secs(30));
        // The first ClientTooManyClones never retries sooner than 2.5 s,
        // where the old 1 s backoff hit the antiflood on a fast restart.
        assert!(
            Refusal::TooManyClones.delay(1, Duration::from_secs(1), 0.0)
                >= Duration::from_millis(2500)
        );
    }

    #[test]
    fn refusal_delay_never_undercuts_the_normal_backoff() {
        let d = Refusal::TooManyClones.delay(1, Duration::from_secs(60), 1.0);
        assert_eq!(d, Duration::from_secs(60));
    }

    #[test]
    fn jitter_unit_is_in_range_and_varies() {
        let picks: Vec<f64> = (0..64).map(|_| jitter_unit()).collect();
        assert!(picks.iter().all(|p| (0.0..1.0).contains(p)));
        let first = picks[0];
        assert!(picks.iter().any(|p| (p - first).abs() > 1e-9));
    }

    fn cfg(initial_ms: u64, max_secs: u64, mult: f64, max_attempts: Option<u32>) -> BackoffConfig {
        BackoffConfig {
            initial: Duration::from_millis(initial_ms),
            max: Duration::from_secs(max_secs),
            multiplier: mult,
            max_attempts,
        }
    }

    #[test]
    fn doubles_until_cap() {
        let mut b = ExponentialBackoff::new(cfg(100, 1, 2.0, None));
        let seq: Vec<u128> = (0..6)
            .map(|_| b.next_delay().unwrap().as_millis())
            .collect();
        // 100, 200, 400, 800, 1000 (cap), 1000 (cap).
        assert_eq!(seq, vec![100, 200, 400, 800, 1000, 1000]);
    }

    #[test]
    fn reset_returns_to_initial() {
        let mut b = ExponentialBackoff::new(cfg(100, 60, 2.0, None));
        let _ = b.next_delay();
        let _ = b.next_delay();
        assert_eq!(b.attempts(), 2);
        b.reset();
        assert_eq!(b.attempts(), 0);
        assert_eq!(b.next_delay().unwrap(), Duration::from_millis(100));
    }

    #[test]
    fn max_attempts_returns_none() {
        let mut b = ExponentialBackoff::new(cfg(50, 60, 2.0, Some(3)));
        assert!(b.next_delay().is_some());
        assert!(b.next_delay().is_some());
        assert!(b.next_delay().is_some());
        assert!(b.next_delay().is_none());
        assert!(b.next_delay().is_none());
    }

    #[test]
    fn multiplier_one_is_constant_backoff() {
        let mut b = ExponentialBackoff::new(cfg(250, 60, 1.0, None));
        for _ in 0..4 {
            assert_eq!(b.next_delay().unwrap(), Duration::from_millis(250));
        }
    }
}
