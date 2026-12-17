use crate::queue::delivery_proto::DeliveryProto;
use crate::queue::strategy::QueueStrategy;
use kumo_api_types::egress_path::{
    ConfigRefreshStrategy, EffectiveCeiling, EffectiveConstraints, MemoryReductionPolicy,
};
use kumo_chrono_helper::{duration_from_nanos, NonZeroDuration, SaturatingSum};
use mlua::prelude::*;
use mlua::UserDataMethods;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use throttle::ThrottleSpec;

const TEN_MINUTES: Duration = Duration::from_secs(10 * 60);
const ONE_MINUTE: Duration = Duration::from_secs(60);

#[derive(Deserialize, Serialize, Debug, Clone, FromLua)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    /// Base retry interval to use in exponential backoff
    #[serde(
        default = "QueueConfig::default_retry_interval",
        with = "duration_serde"
    )]
    pub retry_interval: NonZeroDuration,

    /// Optional cap on the computed retry interval.
    /// Set to the same number as retry_interval to
    /// prevent using exponential backoff
    #[serde(default, with = "duration_serde")]
    pub max_retry_interval: Option<NonZeroDuration>,

    /// Limits how long a message can remain in the queue
    #[serde(default = "QueueConfig::default_max_age", with = "duration_serde")]
    pub max_age: Duration,

    /// Specifies which egress pool should be used when
    /// delivering these messages
    #[serde(default)]
    pub egress_pool: Option<String>,

    /// The rate at which messages are allowed to move from
    /// the scheduled queue and into the ready queue
    #[serde(default)]
    pub max_message_rate: Option<ThrottleSpec>,

    #[serde(default)]
    pub protocol: DeliveryProto,

    /// How long to wait after the queue is idle before reaping
    /// and removing the scheduled queue from memory
    #[serde(
        default = "QueueConfig::default_reap_interval",
        with = "duration_serde"
    )]
    pub reap_interval: Duration,

    /// How long to wait between calls to get_queue_config for
    /// any given scheduled queue. Making this longer uses fewer
    /// resources (in aggregate) but means that it will take longer
    /// to detect and adjust to changes in the queue configuration.
    #[serde(
        default = "QueueConfig::default_refresh_interval",
        with = "duration_serde"
    )]
    pub refresh_interval: Duration,

    #[serde(with = "duration_serde", default)]
    pub timerwheel_tick_interval: Option<Duration>,

    #[serde(default)]
    pub strategy: QueueStrategy,

    #[serde(default)]
    pub refresh_strategy: ConfigRefreshStrategy,

    /// Specify an explicit provider name that should apply to this
    /// queue. The provider name will be used when computing metrics
    /// rollups by provider. If omitted, then a provider derived
    /// from the site_name, which is in turn derived from the
    /// routing_domain for this queue, will be used instead.
    #[serde(default)]
    pub provider_name: Option<String>,

    #[serde(default)]
    pub shrink_policy: Vec<QueueShrinkPolicy>,

    /// When to retry messages that are loaded from the spool
    /// during startup
    #[serde(default)]
    pub spool_in_strategy: SpoolInStrategy,
}

#[derive(Deserialize, Serialize, Debug, Clone, FromLua, Default, Copy, PartialEq, Eq)]
pub enum SpoolInStrategy {
    /// Messages are due immediately
    #[default]
    Immediate,
    /// Messages continue with the retry schedule inferred from their age
    RetrySchedule,
}

#[derive(Deserialize, Serialize, Debug, Clone, FromLua)]
#[serde(deny_unknown_fields)]
pub struct QueueShrinkPolicy {
    #[serde(with = "duration_serde")]
    pub interval: Duration,
    pub policy: MemoryReductionPolicy,
}

impl LuaUserData for QueueConfig {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        config::impl_pairs_and_index(methods);
    }
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            retry_interval: Self::default_retry_interval(),
            max_retry_interval: None,
            max_age: Self::default_max_age(),
            egress_pool: None,
            protocol: DeliveryProto::default(),
            max_message_rate: None,
            reap_interval: Self::default_reap_interval(),
            refresh_interval: Self::default_refresh_interval(),
            strategy: QueueStrategy::default(),
            timerwheel_tick_interval: None,
            refresh_strategy: ConfigRefreshStrategy::default(),
            provider_name: None,
            shrink_policy: Default::default(),
            spool_in_strategy: SpoolInStrategy::default(),
        }
    }
}

impl QueueConfig {
    /// Compute the throughput ceilings implied by the queue config.
    /// Currently surfaces `max_message_rate`, which gates promotion
    /// of messages from this scheduled queue into its ready queue.
    /// Other axes are left empty since the queue config does not
    /// directly constrain them; merging this into the egress path
    /// constraints folds the scheduled-queue rate into the
    /// message-rate minimum.
    pub fn compute_constraints(&self) -> EffectiveConstraints {
        let max_message_rate = self.max_message_rate.as_ref().map(|spec| EffectiveCeiling {
            value: spec.limit as f64 / spec.period as f64,
            source: kumo_api_types::egress_path::CeilingSource::Other {
                name: "scheduled queue max_message_rate".to_string(),
            },
            display: spec.to_string(),
        });

        EffectiveConstraints {
            // QueueConfig doesn't define concurrency; merge_axis on
            // EffectiveConstraints expects a concrete value, so use
            // an open ceiling (f64::INFINITY) that always loses the
            // min comparison and is rendered as the path-derived
            // value.
            max_concurrent_dispatchers: EffectiveCeiling {
                value: f64::INFINITY,
                source: kumo_api_types::egress_path::CeilingSource::Other {
                    name: "queue config".to_string(),
                },
                display: "∞".to_string(),
            },
            max_message_rate,
            max_message_rate_declared: None,
            max_connection_rate: None,
            max_source_selection_rate: None,
        }
    }

    fn default_retry_interval() -> NonZeroDuration {
        NonZeroDuration::from_secs::<{ 20 * 60 }>()
    }

    fn default_max_age() -> Duration {
        Duration::from_secs(86400 * 7) // 1 week
    }

    fn default_reap_interval() -> Duration {
        TEN_MINUTES
    }

    fn default_refresh_interval() -> Duration {
        ONE_MINUTE
    }

    /// Returns the configured max_age, clamped to `chrono::Duration::MAX`
    /// for a value meant as "forever".
    pub fn get_max_age(&self) -> chrono::Duration {
        chrono::Duration::from_std(self.max_age).unwrap_or(chrono::Duration::MAX)
    }

    /// Returns the number of attempts a message of the given `age` has had,
    /// assuming that each attempt waited out its full backoff delay.
    pub fn infer_num_attempts(&self, age: chrono::Duration) -> u16 {
        let age = age.to_std().unwrap_or_default();
        let mut elapsed = Duration::ZERO;
        let mut num_attempts: u16 = 0;

        loop {
            let delay = self.backoff_delay(num_attempts);
            if delay == self.backoff_delay(num_attempts.saturating_add(1)) {
                // Every remaining attempt waits the same delay, so count them
                // by division rather than one at a time.
                let remaining = age
                    .saturating_sub(elapsed)
                    .as_nanos()
                    .checked_div(delay.as_nanos())
                    .unwrap_or(u128::MAX);
                return num_attempts.saturating_add(u16::try_from(remaining).unwrap_or(u16::MAX));
            }
            match elapsed.checked_add(delay) {
                Some(next) if next <= age => {
                    elapsed = next;
                    num_attempts = num_attempts.saturating_add(1);
                }
                _ => return num_attempts,
            }
        }
    }

    pub fn delay_for_attempt(&self, attempt: u16) -> chrono::Duration {
        chrono::Duration::from_std(self.backoff_delay(attempt)).unwrap_or(chrono::Duration::MAX)
    }

    /// Returns `retry_interval` doubled `attempt` times, capped at
    /// `max_retry_interval`.
    fn backoff_delay(&self, attempt: u16) -> Duration {
        let backoff = 1u128.checked_shl(u32::from(attempt)).unwrap_or(u128::MAX);
        let delay =
            duration_from_nanos(self.retry_interval.get().as_nanos().saturating_mul(backoff));
        match self.max_retry_interval {
            Some(limit) => delay.min(limit.get()),
            None => delay,
        }
    }

    /// Compute the delay from the current point in time until
    /// the next due time for a hypothetical message whose
    /// num_attempts and age (the duration
    /// since it was created, until the current point in time
    /// when this function is being called) are given.
    ///
    /// age therefore implies the `now` value.
    ///
    /// Returns Some(delay) if the delay from now is within the
    /// max_age defined by the queue config, or None if the
    /// overall delay (since creation of the message) exceeds
    /// the allowed max_age.
    pub fn compute_delay_based_on_age(
        &self,
        num_attempts: u16,
        age: chrono::Duration,
    ) -> Option<chrono::Duration> {
        let max_age = self.get_max_age();
        if age >= max_age {
            return None;
        }

        // Compute the delay from the creation time of the message
        // based on the number of attempts
        let overall_delay = (1..num_attempts)
            .map(|i| self.delay_for_attempt(i))
            .saturating_sum();

        if overall_delay >= max_age {
            // It would be outside the permitted age
            None
        } else {
            Some(
                // adjust to be relative to the `now` time implied by `age`,
                // and ensure that it cannot be negative
                overall_delay
                    .checked_sub(&age)
                    .unwrap_or_else(chrono::Duration::zero)
                    .max(chrono::Duration::zero()),
            )
        }
    }

    /// Compute the delay from the current point in time until
    /// the next due time for a hypothetical message whose
    /// num_attempts and age (the duration
    /// since it was created, until the current point in time
    /// when this function is being called) are given.
    ///
    /// age therefore implies the `now` value.
    ///
    /// This function does not care about max_age.
    pub fn compute_delay_based_on_age_ignoring_max_age(
        &self,
        num_attempts: u16,
        age: chrono::Duration,
    ) -> chrono::Duration {
        let overall_delay = (1..num_attempts)
            .map(|i| self.delay_for_attempt(i))
            .saturating_sum();

        // adjust to be relative to the `now` time implied by `age`,
        // and ensure that it cannot be negative
        overall_delay
            .checked_sub(&age)
            .unwrap_or_else(chrono::Duration::zero)
            .max(chrono::Duration::zero())
    }

    /// Compute the delay from the current point in time until the next
    /// retry of a message of the given age, where num_attempts is the
    /// result of infer_num_attempts for that age.
    ///
    /// Returns zero if num_attempts is 0, as the message may never have
    /// been attempted.
    pub fn delay_until_next_retry(
        &self,
        num_attempts: u16,
        age: chrono::Duration,
    ) -> chrono::Duration {
        if num_attempts == 0 {
            return chrono::Duration::zero();
        }

        (0..=num_attempts)
            .map(|i| self.delay_for_attempt(i))
            .saturating_sum()
            .checked_sub(&age)
            .unwrap_or_else(chrono::Duration::zero)
            .max(chrono::Duration::zero())
    }
}
