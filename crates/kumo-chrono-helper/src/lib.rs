use std::time::Duration;

mod datetime;

pub use chrono::{self, TimeZone, Utc};
pub use datetime::{ts_seconds, DateTime};

// chrono has a slightly awkward API that returns Option<T> in
// a few cases; for small constant values it makes the call site
// more complex, especially because the internally panicking variants
// of the constructor methods are now deprecated, forcing the call
// site to translate to an error inline or otherwise expect()
// the error away.
// This little crate exposes a few constants for infallible cases
// and wrapper functions that explain the error condition for the others.

#[allow(deprecated)]
pub const MINUTE: chrono::Duration = chrono::Duration::minutes(1);

#[allow(deprecated)]
pub const SECOND: chrono::Duration = chrono::Duration::seconds(1);

#[allow(deprecated)]
pub const HOUR: chrono::Duration = chrono::Duration::hours(1);

pub fn seconds(seconds: i64) -> anyhow::Result<chrono::Duration> {
    chrono::Duration::try_seconds(seconds).ok_or_else(|| {
        anyhow::anyhow!("{seconds} is out of range for chrono::Duration::try_seconds")
    })
}

pub fn minutes(minutes: i64) -> anyhow::Result<chrono::Duration> {
    chrono::Duration::try_minutes(minutes).ok_or_else(|| {
        anyhow::anyhow!("{minutes} is out of range for chrono::Duration::try_minutes")
    })
}

pub fn days(days: i64) -> anyhow::Result<chrono::Duration> {
    chrono::Duration::try_days(days)
        .ok_or_else(|| anyhow::anyhow!("{days} is out of range for chrono::Duration::try_days"))
}

/// The longest delay [`Instant::saturating_add`] adds: roughly 30 years. Larger
/// delays overflow the clock on some platforms (100 years does on FreeBSD, 1000
/// years on macOS). Tokio clamps its sleeps to the same bound.
pub const FAR_FUTURE: Duration = Duration::from_secs(86400 * 365 * 30);

/// A monotonic clock instant whose arithmetic cannot panic.
///
/// Both `std::time::Instant` and `tokio::time::Instant` implement `+`/`-` that
/// panic when the result is out of range. This wrapper omits those operators
/// and exposes only `checked_*` arithmetic that returns `None` on overflow,
/// obliging the caller to handle the out-of-range case instead of risking a
/// panic. It wraps `tokio::time::Instant` to follow tokio's test clock, and
/// converts to and from both the std and tokio instants at interop boundaries.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[allow(clippy::disallowed_types)]
pub struct Instant(tokio::time::Instant);

impl Instant {
    /// Returns an instant corresponding to now.
    #[allow(clippy::disallowed_types)]
    pub fn now() -> Self {
        Self(tokio::time::Instant::now())
    }

    /// Returns the instant `duration` after this one, or `None` if that would
    /// overflow the underlying representation.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }

    /// Returns the instant `duration` before this one, or `None` if that would
    /// underflow the underlying representation.
    pub fn checked_sub(self, duration: Duration) -> Option<Self> {
        self.0.checked_sub(duration).map(Self)
    }

    /// Returns the duration elapsed from `earlier` to this instant, or `None`
    /// if `earlier` is later than this instant.
    pub fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        self.0.checked_duration_since(earlier.0)
    }

    /// Returns the duration elapsed from `earlier` to this instant, or a zero
    /// duration if `earlier` is later than this instant.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_duration_since(earlier.0)
    }

    /// Returns the duration elapsed since this instant, or `None` if this
    /// instant is later than now.
    pub fn checked_elapsed(self) -> Option<Duration> {
        Self::now().checked_duration_since(self)
    }

    /// Returns the duration elapsed since this instant, or a zero duration if
    /// this instant is later than now.
    pub fn saturating_elapsed(self) -> Duration {
        Self::now().saturating_duration_since(self)
    }

    /// Returns the instant `duration` after this one, with `duration` clamped
    /// to [`FAR_FUTURE`]. Use this where a very long duration means "never",
    /// such as a configured timeout or suspension.
    pub fn saturating_add(self, duration: Duration) -> Self {
        self.checked_add(duration.min(FAR_FUTURE)).unwrap_or(self)
    }
}

impl std::fmt::Debug for Instant {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.0.fmt(fmt)
    }
}

// Conversion to and from the raw std/tokio types is all this module does.
#[allow(clippy::disallowed_types)]
mod instant_interop {
    use super::Instant;

    impl From<std::time::Instant> for Instant {
        fn from(instant: std::time::Instant) -> Self {
            Self(tokio::time::Instant::from_std(instant))
        }
    }

    impl From<tokio::time::Instant> for Instant {
        fn from(instant: tokio::time::Instant) -> Self {
            Self(instant)
        }
    }

    impl From<Instant> for std::time::Instant {
        fn from(instant: Instant) -> Self {
            instant.0.into_std()
        }
    }

    impl From<Instant> for tokio::time::Instant {
        fn from(instant: Instant) -> Self {
            instant.0
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn saturating_add_within_range_matches_checked_add() {
        let now = Instant::now();
        let delay = Duration::from_secs(60);
        assert_eq!(now.saturating_add(delay), now.checked_add(delay).unwrap());
    }

    #[test]
    fn saturating_add_clamps_to_far_future() {
        let now = Instant::now();
        assert_eq!(
            now.saturating_add(Duration::MAX),
            now.checked_add(FAR_FUTURE).unwrap()
        );
    }
}
