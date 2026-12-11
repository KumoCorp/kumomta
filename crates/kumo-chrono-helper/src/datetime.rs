use crate::FAR_FUTURE;
use chrono::format::{DelayedFormat, Item, ParseResult, StrftimeItems};
use chrono::{Datelike, FixedOffset, LocalResult, TimeDelta, TimeZone, Timelike, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::str::FromStr;
use std::time::Duration;

// A panic in a const fires at compile time: a bad FAR_FUTURE fails the
// build, not the running binary.
const FAR_FUTURE_DELTA: TimeDelta = match TimeDelta::from_std(FAR_FUTURE) {
    Ok(delta) => delta,
    Err(_) => panic!("FAR_FUTURE must fit in a TimeDelta"),
};

/// A timezone-aware date and time whose arithmetic cannot panic.
///
/// `chrono::DateTime` implements `+`/`-` with a `TimeDelta` that panic when
/// the result is out of range. This wrapper omits those operators and exposes
/// only arithmetic that reports or clamps overflow. It serializes exactly as
/// `chrono::DateTime` does, and converts to and from it at interop boundaries.
#[allow(clippy::disallowed_types)]
pub struct DateTime<Tz: TimeZone>(chrono::DateTime<Tz>);

impl DateTime<Utc> {
    /// The latest date and time that can be represented.
    #[allow(clippy::disallowed_types)]
    pub const MAX_UTC: Self = Self(chrono::DateTime::<Utc>::MAX_UTC);

    /// The earliest date and time that can be represented.
    #[allow(clippy::disallowed_types)]
    pub const MIN_UTC: Self = Self(chrono::DateTime::<Utc>::MIN_UTC);

    /// The Unix epoch, 1970-01-01 00:00:00 UTC.
    #[allow(clippy::disallowed_types)]
    pub const UNIX_EPOCH: Self = Self(chrono::DateTime::<Utc>::UNIX_EPOCH);

    /// Returns the current date and time in UTC.
    #[allow(clippy::disallowed_methods)]
    pub fn now() -> Self {
        Self(Utc::now())
    }

    /// Returns the date and time `secs` seconds plus `nsecs` nanoseconds after
    /// the Unix epoch, or `None` if that is out of range or `nsecs` is not a
    /// valid nanosecond count.
    #[allow(clippy::disallowed_types)]
    pub fn from_timestamp(secs: i64, nsecs: u32) -> Option<Self> {
        chrono::DateTime::from_timestamp(secs, nsecs).map(Self)
    }

    /// Returns this date and time plus `rhs`, with `rhs` clamped to
    /// [`FAR_FUTURE`] in either direction. Use this where a very long duration
    /// means "never", such as a configured expiry or suspension. Without the
    /// clamp, a large enough `rhs` would produce a year field with more than
    /// four digits, which most RFC 3339 parsers reject.
    pub fn saturating_add_signed(self, rhs: TimeDelta) -> Self {
        let rhs = rhs.clamp(-FAR_FUTURE_DELTA, FAR_FUTURE_DELTA);
        // self can still be close enough to MIN_UTC/MAX_UTC that adding the
        // clamped rhs overflows; clamp to that limit instead.
        self.checked_add_signed(rhs)
            .unwrap_or(if rhs < TimeDelta::zero() {
                Self::MIN_UTC
            } else {
                Self::MAX_UTC
            })
    }

    /// Returns this date and time plus `duration`, clamped as
    /// [`Self::saturating_add_signed`] clamps.
    pub fn saturating_add(self, duration: Duration) -> Self {
        self.saturating_add_signed(
            TimeDelta::from_std(duration.min(FAR_FUTURE)).unwrap_or(FAR_FUTURE_DELTA),
        )
    }

    /// Returns this date and time minus `duration`, clamped as
    /// [`Self::saturating_add_signed`] clamps.
    pub fn saturating_sub(self, duration: Duration) -> Self {
        let delta = TimeDelta::from_std(duration.min(FAR_FUTURE)).unwrap_or(FAR_FUTURE_DELTA);
        self.checked_sub_signed(delta).unwrap_or(Self::MIN_UTC)
    }

    /// Returns the date and time `secs` seconds after the Unix epoch, or
    /// `None` if that is out of range.
    #[allow(clippy::disallowed_types)]
    pub fn from_timestamp_secs(secs: i64) -> Option<Self> {
        chrono::DateTime::from_timestamp_secs(secs).map(Self)
    }
}

impl DateTime<FixedOffset> {
    /// Parses an RFC 3339 date and time, such as `1996-12-19T16:39:57-08:00`,
    /// keeping its offset.
    #[allow(clippy::disallowed_types)]
    pub fn parse_from_rfc3339(s: &str) -> ParseResult<Self> {
        chrono::DateTime::parse_from_rfc3339(s).map(Self)
    }
}

impl<Tz: TimeZone> DateTime<Tz> {
    /// Returns the date and time in `tz` with the given calendar fields, in the
    /// same form as [`TimeZone::with_ymd_and_hms`]: none, one, or (across a
    /// fold in local time) two matching instants.
    pub fn with_ymd_and_hms(
        tz: &Tz,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        min: u32,
        sec: u32,
    ) -> LocalResult<Self> {
        #[allow(clippy::disallowed_methods)]
        tz.with_ymd_and_hms(year, month, day, hour, min, sec)
            .map(Self)
    }

    /// Returns the offset from UTC of this date and time.
    pub fn offset(&self) -> &Tz::Offset {
        self.0.offset()
    }

    /// Returns the date and time in UTC, without a timezone. Callers
    /// outside this crate must add `#[allow(clippy::disallowed_methods)]`
    /// to call it.
    #[allow(clippy::disallowed_types)]
    pub fn naive_utc(&self) -> chrono::NaiveDateTime {
        self.0.naive_utc()
    }

    /// Returns the same instant expressed in UTC.
    pub fn to_utc(&self) -> DateTime<Utc> {
        DateTime(self.0.to_utc())
    }

    /// Returns the number of whole seconds since the Unix epoch.
    pub fn timestamp(&self) -> i64 {
        self.0.timestamp()
    }

    /// Returns the number of whole milliseconds since the Unix epoch.
    pub fn timestamp_millis(&self) -> i64 {
        self.0.timestamp_millis()
    }

    /// Returns the year in this date's timezone.
    pub fn year(&self) -> i32 {
        self.0.year()
    }

    /// Returns the month in this date's timezone, starting from 1.
    pub fn month(&self) -> u32 {
        self.0.month()
    }

    /// Returns the day of the month in this date's timezone, starting from 1.
    pub fn day(&self) -> u32 {
        self.0.day()
    }

    /// Returns the day of the week in this date's timezone.
    pub fn weekday(&self) -> chrono::Weekday {
        self.0.weekday()
    }

    /// Returns the hour in this date's timezone, from 0 to 23.
    pub fn hour(&self) -> u32 {
        self.0.hour()
    }

    /// Returns the minute in this date's timezone, from 0 to 59.
    pub fn minute(&self) -> u32 {
        self.0.minute()
    }

    /// Returns the second in this date's timezone, from 0 to 59.
    pub fn second(&self) -> u32 {
        self.0.second()
    }

    /// Returns this date and time plus `rhs`, or `None` if that is out of
    /// range.
    pub fn checked_add_signed(self, rhs: TimeDelta) -> Option<Self> {
        self.0.checked_add_signed(rhs).map(Self)
    }

    /// Returns this date and time minus `rhs`, or `None` if that is out of
    /// range.
    pub fn checked_sub_signed(self, rhs: TimeDelta) -> Option<Self> {
        self.0.checked_sub_signed(rhs).map(Self)
    }

    /// Returns the same instant expressed in the timezone `tz`.
    pub fn with_timezone<Tz2: TimeZone>(&self, tz: &Tz2) -> DateTime<Tz2> {
        DateTime(self.0.with_timezone(tz))
    }

    /// Returns an RFC 3339 representation, such as `1996-12-19T16:39:57-08:00`.
    pub fn to_rfc3339(&self) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        self.0.to_rfc3339()
    }

    /// Formats with a strftime-style format string. The syntax is documented at
    /// [`chrono::format::strftime`].
    pub fn format<'a>(&self, fmt: &'a str) -> DelayedFormat<StrftimeItems<'a>>
    where
        Tz::Offset: std::fmt::Display,
    {
        self.0.format(fmt)
    }

    /// Formats with pre-parsed format items, such as those produced by
    /// [`StrftimeItems`].
    pub fn format_with_items<'a, I, B>(&self, items: I) -> DelayedFormat<I>
    where
        I: Iterator<Item = B> + Clone,
        B: Borrow<Item<'a>>,
        Tz::Offset: std::fmt::Display,
    {
        self.0.format_with_items(items)
    }

    /// Returns the time elapsed from `earlier` to this date and time, negative
    /// when `earlier` is later. Because `TimeDelta` can represent the full
    /// range of `DateTime`, this cannot overflow.
    pub fn signed_duration_since<Tz2: TimeZone>(
        &self,
        earlier: impl Borrow<DateTime<Tz2>>,
    ) -> TimeDelta {
        self.0
            .naive_utc()
            .signed_duration_since(earlier.borrow().0.naive_utc())
    }
}

impl<Tz: TimeZone> Clone for DateTime<Tz> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<Tz: TimeZone> Copy for DateTime<Tz> where <Tz as TimeZone>::Offset: Copy {}

#[allow(clippy::disallowed_types)]
impl<Tz: TimeZone> Default for DateTime<Tz>
where
    chrono::DateTime<Tz>: Default,
{
    fn default() -> Self {
        Self(chrono::DateTime::default())
    }
}

impl From<DateTime<FixedOffset>> for DateTime<Utc> {
    fn from(datetime: DateTime<FixedOffset>) -> Self {
        datetime.to_utc()
    }
}

impl From<DateTime<Utc>> for DateTime<FixedOffset> {
    fn from(datetime: DateTime<Utc>) -> Self {
        Self(datetime.0.into())
    }
}

impl<Tz: TimeZone, Tz2: TimeZone> PartialEq<DateTime<Tz2>> for DateTime<Tz> {
    fn eq(&self, other: &DateTime<Tz2>) -> bool {
        self.0 == other.0
    }
}

impl<Tz: TimeZone> Eq for DateTime<Tz> {}

impl<Tz: TimeZone, Tz2: TimeZone> PartialOrd<DateTime<Tz2>> for DateTime<Tz> {
    fn partial_cmp(&self, other: &DateTime<Tz2>) -> Option<Ordering> {
        self.0.partial_cmp(&other.0)
    }
}

impl<Tz: TimeZone> Ord for DateTime<Tz> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<Tz: TimeZone> Hash for DateTime<Tz> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state)
    }
}

impl<Tz: TimeZone> std::fmt::Debug for DateTime<Tz> {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.0.fmt(fmt)
    }
}

impl<Tz: TimeZone> std::fmt::Display for DateTime<Tz>
where
    Tz::Offset: std::fmt::Display,
{
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.0.fmt(fmt)
    }
}

#[allow(clippy::disallowed_types)]
impl<Tz: TimeZone> FromStr for DateTime<Tz>
where
    chrono::DateTime<Tz>: FromStr,
{
    type Err = <chrono::DateTime<Tz> as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        chrono::DateTime::<Tz>::from_str(s).map(Self)
    }
}

impl<Tz: TimeZone> Serialize for DateTime<Tz> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

#[allow(clippy::disallowed_types)]
impl<'de, Tz: TimeZone> Deserialize<'de> for DateTime<Tz>
where
    chrono::DateTime<Tz>: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        chrono::DateTime::<Tz>::deserialize(deserializer).map(Self)
    }
}

/// Serializes a `DateTime<Utc>` as whole seconds since the Unix epoch, for use
/// with `#[serde(with = "kumo_chrono_helper::ts_seconds")]`. The format is the
/// same as `chrono::serde::ts_seconds`.
pub mod ts_seconds {
    use super::DateTime;
    use chrono::Utc;
    use serde::{Deserializer, Serializer};

    /// Serializes `datetime` as whole seconds since the Unix epoch.
    pub fn serialize<S: Serializer>(
        datetime: &DateTime<Utc>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        chrono::serde::ts_seconds::serialize(&datetime.0, serializer)
    }

    /// Deserializes whole seconds since the Unix epoch.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DateTime<Utc>, D::Error> {
        chrono::serde::ts_seconds::deserialize(deserializer).map(DateTime)
    }
}

// Conversion to and from the raw chrono type is all this module does.
#[allow(clippy::disallowed_types)]
mod interop {
    use super::DateTime;
    use chrono::TimeZone;

    impl<Tz: TimeZone> From<chrono::DateTime<Tz>> for DateTime<Tz> {
        fn from(datetime: chrono::DateTime<Tz>) -> Self {
            Self(datetime)
        }
    }

    impl<Tz: TimeZone> From<DateTime<Tz>> for chrono::DateTime<Tz> {
        fn from(datetime: DateTime<Tz>) -> Self {
            datetime.0
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn saturating_add_clamps_to_far_future() {
        let now = DateTime::now();
        let far = now.checked_add_signed(FAR_FUTURE_DELTA).unwrap();
        k9::assert_equal!(now.saturating_add(Duration::MAX), far);
        k9::assert_equal!(now.saturating_add_signed(TimeDelta::MAX), far);
    }

    #[test]
    fn saturating_sub_clamps_to_far_future() {
        let now = DateTime::now();
        k9::assert_equal!(
            now.saturating_sub(Duration::MAX),
            now.checked_sub_signed(FAR_FUTURE_DELTA).unwrap()
        );
    }

    #[test]
    fn saturating_add_signed_at_range_end_clamps_to_limit() {
        let second = TimeDelta::new(1, 0).unwrap();
        k9::assert_equal!(
            DateTime::MAX_UTC.saturating_add_signed(second),
            DateTime::MAX_UTC
        );
        k9::assert_equal!(
            DateTime::MIN_UTC.saturating_add_signed(-second),
            DateTime::MIN_UTC
        );
    }

    #[test]
    #[allow(clippy::disallowed_types)]
    fn serializes_as_chrono_does() {
        let raw = chrono::DateTime::parse_from_rfc3339("2026-07-02T18:55:38.5+02:00").unwrap();
        let wrapped = DateTime::from(raw);
        let json = serde_json::to_string(&wrapped).unwrap();
        k9::assert_equal!(json, serde_json::to_string(&raw).unwrap());
        let back: DateTime<FixedOffset> = serde_json::from_str(&json).unwrap();
        k9::assert_equal!(back, wrapped);
    }

    #[test]
    #[allow(clippy::disallowed_types)]
    fn ts_seconds_matches_chrono() {
        #[derive(Serialize, Deserialize)]
        struct Wrapped(#[serde(with = "ts_seconds")] DateTime<Utc>);
        #[derive(Serialize)]
        struct Raw(#[serde(with = "chrono::serde::ts_seconds")] chrono::DateTime<Utc>);

        let when = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let json = serde_json::to_string(&Wrapped(when)).unwrap();
        k9::assert_equal!(json, serde_json::to_string(&Raw(when.into())).unwrap());
        let back: Wrapped = serde_json::from_str(&json).unwrap();
        k9::assert_equal!(back.0, when);
    }
}
