use std::num::NonZeroU64;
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

// Only called from `const` initializers below, where Rust evaluates the
// panic at compile time, so an out-of-range literal fails the build
// instead of panicking at runtime.
const fn const_delta(delta: Option<chrono::Duration>) -> chrono::Duration {
    match delta {
        Some(delta) => delta,
        None => panic!("constant TimeDelta is out of range"),
    }
}

pub const MINUTE: chrono::Duration = const_delta(chrono::Duration::try_minutes(1));

pub const SECOND: chrono::Duration = const_delta(chrono::Duration::try_seconds(1));

pub const HOUR: chrono::Duration = const_delta(chrono::Duration::try_hours(1));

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

/// Converts a number of seconds to a `Duration`, clamping a value too large
/// to represent to `Duration::MAX`. Returns an error for a negative or NaN
/// value.
pub fn duration_from_secs_f64(secs: f64) -> anyhow::Result<Duration> {
    if secs.is_nan() {
        anyhow::bail!("duration of NaN seconds is invalid");
    }
    if secs < 0.0 {
        anyhow::bail!("duration of {secs} seconds is invalid because it is negative");
    }
    Ok(Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX))
}

/// Returns `duration` scaled by `factor`, clamped to `Duration::MAX`.
/// Returns an error for a negative or NaN `factor`.
pub fn duration_mul_f64(duration: Duration, factor: f64) -> anyhow::Result<Duration> {
    duration_from_secs_f64(duration.as_secs_f64() * factor)
}

/// Returns an interval that ticks immediately and then every `period`.
/// Returns an error for a zero `period`.
#[allow(clippy::disallowed_methods)]
pub fn interval(period: Duration) -> anyhow::Result<tokio::time::Interval> {
    if period.is_zero() {
        anyhow::bail!("interval period must be non-zero");
    }
    Ok(tokio::time::interval(period))
}

/// Returns an interval that first ticks at `start` and then every `period`.
/// Returns an error for a zero `period`.
#[allow(clippy::disallowed_methods)]
pub fn interval_at(start: Instant, period: Duration) -> anyhow::Result<tokio::time::Interval> {
    if period.is_zero() {
        anyhow::bail!("interval period must be non-zero");
    }
    Ok(tokio::time::interval_at(start.into(), period))
}

/// Returns `duration` divided by `divisor`, rounded down to the nanosecond.
pub fn duration_div(duration: Duration, divisor: NonZeroU64) -> Duration {
    duration_from_nanos(duration.as_nanos() / u128::from(divisor.get()))
}

/// Returns a `Duration` of `nanos` nanoseconds, clamped to `Duration::MAX`.
pub fn duration_from_nanos(nanos: u128) -> Duration {
    match u64::try_from(nanos / 1_000_000_000) {
        Ok(secs) => Duration::from_secs(secs)
            .saturating_add(Duration::from_nanos((nanos % 1_000_000_000) as u64)),
        Err(_) => Duration::MAX,
    }
}

/// A `Duration` that is greater than zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NonZeroDuration(Duration);

impl NonZeroDuration {
    /// Returns `duration` as a `NonZeroDuration`, or `None` if it is zero.
    pub const fn new(duration: Duration) -> Option<Self> {
        if duration.is_zero() {
            None
        } else {
            Some(Self(duration))
        }
    }

    /// Returns a duration of `SECS` seconds. A `SECS` of zero fails to
    /// compile.
    pub const fn from_secs<const SECS: u64>() -> Self {
        const { assert!(SECS > 0, "a NonZeroDuration must be greater than zero") };
        Self(Duration::from_secs(SECS))
    }

    /// Returns a duration of `MILLIS` milliseconds. A `MILLIS` of zero fails
    /// to compile.
    pub const fn from_millis<const MILLIS: u64>() -> Self {
        const { assert!(MILLIS > 0, "a NonZeroDuration must be greater than zero") };
        Self(Duration::from_millis(MILLIS))
    }

    /// Returns the duration.
    pub const fn get(self) -> Duration {
        self.0
    }
}

/// Addition that saturates at the minimum and maximum of the type.
pub trait SaturatingAdd: Default {
    fn add_saturating(self, rhs: Self) -> Self;
}

macro_rules! saturating_add_inherent {
    ($($t:ty),*) => {
        $(
            impl SaturatingAdd for $t {
                fn add_saturating(self, rhs: Self) -> Self {
                    self.saturating_add(rhs)
                }
            }
        )*
    };
}

saturating_add_inherent!(Duration, u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize);

// IEEE 754 arithmetic clamps float overflow to infinity, so plain `+` is
// already saturating.
impl SaturatingAdd for f32 {
    fn add_saturating(self, rhs: Self) -> Self {
        self + rhs
    }
}

impl SaturatingAdd for chrono::TimeDelta {
    fn add_saturating(self, rhs: Self) -> Self {
        self.checked_add(&rhs).unwrap_or(if rhs < Self::zero() {
            Self::MIN
        } else {
            Self::MAX
        })
    }
}

impl SaturatingAdd for f64 {
    fn add_saturating(self, rhs: Self) -> Self {
        self + rhs
    }
}

/// Sums an iterator, saturating at the minimum and maximum of the item type.
pub trait SaturatingSum: Iterator {
    fn saturating_sum(self) -> Self::Item
    where
        Self: Sized,
        Self::Item: SaturatingAdd,
    {
        self.fold(Self::Item::default(), SaturatingAdd::add_saturating)
    }
}

impl<I: Iterator> SaturatingSum for I {}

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
    fn duration_from_secs_f64_converts_in_range_values() {
        k9::assert_equal!(
            duration_from_secs_f64(1.5).unwrap(),
            Duration::from_millis(1500)
        );
        k9::assert_equal!(duration_from_secs_f64(0.0).unwrap(), Duration::ZERO);
    }

    #[test]
    fn duration_from_secs_f64_clamps_large_values() {
        k9::assert_equal!(duration_from_secs_f64(1e30).unwrap(), Duration::MAX);
        k9::assert_equal!(
            duration_from_secs_f64(f64::INFINITY).unwrap(),
            Duration::MAX
        );
    }

    #[test]
    fn duration_from_secs_f64_rejects_negative_and_nan() {
        k9::assert_equal!(
            duration_from_secs_f64(-1.0).unwrap_err().to_string(),
            "duration of -1 seconds is invalid because it is negative"
        );
        k9::assert_equal!(
            duration_from_secs_f64(f64::NEG_INFINITY)
                .unwrap_err()
                .to_string(),
            "duration of -inf seconds is invalid because it is negative"
        );
        k9::assert_equal!(
            duration_from_secs_f64(f64::NAN).unwrap_err().to_string(),
            "duration of NaN seconds is invalid"
        );
    }

    #[test]
    fn duration_mul_f64_scales() {
        k9::assert_equal!(
            duration_mul_f64(Duration::from_secs(60), 0.75).unwrap(),
            Duration::from_secs(45)
        );
        k9::assert_equal!(duration_mul_f64(Duration::MAX, 2.0).unwrap(), Duration::MAX);
        k9::assert_equal!(
            duration_mul_f64(Duration::from_secs(1), -1.0)
                .unwrap_err()
                .to_string(),
            "duration of -1 seconds is invalid because it is negative"
        );
    }

    #[tokio::test]
    async fn interval_rejects_zero_period() {
        k9::assert_equal!(
            interval(Duration::ZERO).unwrap_err().to_string(),
            "interval period must be non-zero"
        );
        k9::assert_equal!(
            interval_at(Instant::now(), Duration::ZERO)
                .unwrap_err()
                .to_string(),
            "interval period must be non-zero"
        );
        k9::assert_equal!(
            interval(Duration::from_secs(1)).unwrap().period(),
            Duration::from_secs(1)
        );
        k9::assert_equal!(
            interval_at(Instant::now(), Duration::from_secs(1))
                .unwrap()
                .period(),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn constants_have_expected_values() {
        k9::assert_equal!(SECOND.num_seconds(), 1);
        k9::assert_equal!(MINUTE.num_seconds(), 60);
        k9::assert_equal!(HOUR.num_seconds(), 3600);
    }

    #[test]
    fn duration_from_nanos_saturates() {
        k9::assert_equal!(
            duration_from_nanos(1_500_000_000),
            Duration::from_millis(1500)
        );
        k9::assert_equal!(duration_from_nanos(Duration::MAX.as_nanos()), Duration::MAX);
        k9::assert_equal!(duration_from_nanos(u128::MAX), Duration::MAX);
    }

    #[test]
    fn non_zero_duration() {
        k9::assert_equal!(NonZeroDuration::new(Duration::ZERO), None);
        k9::assert_equal!(
            NonZeroDuration::from_secs::<10>().get(),
            Duration::from_secs(10)
        );
        k9::assert_equal!(
            NonZeroDuration::from_millis::<500>().get(),
            Duration::from_millis(500)
        );
        k9::assert_equal!(
            NonZeroDuration::new(Duration::from_millis(500)).map(NonZeroDuration::get),
            Some(Duration::from_millis(500))
        );
    }

    #[test]
    fn time_delta_saturating_sum() {
        k9::assert_equal!(
            [HOUR, MINUTE].into_iter().saturating_sum(),
            chrono::TimeDelta::try_seconds(3660).unwrap()
        );
        k9::assert_equal!(
            [chrono::TimeDelta::MAX, SECOND]
                .into_iter()
                .saturating_sum(),
            chrono::TimeDelta::MAX
        );
        k9::assert_equal!(
            [chrono::TimeDelta::MIN, -SECOND]
                .into_iter()
                .saturating_sum(),
            chrono::TimeDelta::MIN
        );
    }

    #[test]
    fn duration_div_divides() {
        let three = NonZeroU64::new(3).unwrap();
        k9::assert_equal!(
            duration_div(Duration::from_secs(1), three),
            Duration::from_nanos(333_333_333)
        );
        k9::assert_equal!(
            duration_div(Duration::from_secs(86400), NonZeroU64::new(50).unwrap()),
            Duration::from_secs(1728)
        );
        k9::assert_equal!(duration_div(Duration::MAX, NonZeroU64::MIN), Duration::MAX);
        k9::assert_equal!(
            duration_div(Duration::MAX, NonZeroU64::MAX),
            Duration::from_nanos(1_000_000_000)
        );
    }

    #[test]
    fn saturating_sum_saturates() {
        k9::assert_equal!(
            [Duration::from_secs(1), Duration::from_secs(2)]
                .into_iter()
                .saturating_sum(),
            Duration::from_secs(3)
        );
        k9::assert_equal!(
            [Duration::MAX, Duration::from_secs(1)]
                .into_iter()
                .saturating_sum(),
            Duration::MAX
        );
        k9::assert_equal!(
            std::iter::empty::<Duration>().saturating_sum(),
            Duration::ZERO
        );
        k9::assert_equal!([u64::MAX, 1].into_iter().saturating_sum(), u64::MAX);
        k9::assert_equal!([i8::MIN, -1].into_iter().saturating_sum(), i8::MIN);
        k9::assert_equal!(
            [f32::MAX, f32::MAX].into_iter().saturating_sum(),
            f32::INFINITY
        );
    }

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
