#![cfg(test)]
use super::*;
use kumo_chrono_helper::NonZeroDuration;

/// Returns the list of delays up until the max_age would be reached
fn compute_schedule(config: &QueueConfig) -> Vec<i64> {
    let mut schedule = vec![];
    let mut age = 0;
    for attempt in 0.. {
        let delay = config.delay_for_attempt(attempt).num_seconds();
        age += delay;
        if age >= config.max_age.as_secs() as i64 {
            return schedule;
        }
        schedule.push(delay);
    }
    unreachable!()
}

#[test]
fn delay_for_attempt_saturates() {
    // The delays must never decrease, and must saturate at
    // chrono::Duration::MAX.
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<10>(),
        max_retry_interval: None,
        ..Default::default()
    };

    let mut previous = chrono::Duration::zero();
    for attempt in 0..=u16::MAX {
        let delay = config.delay_for_attempt(attempt);
        assert!(
            delay >= previous,
            "attempt {attempt} produced {delay}, less than the previous delay {previous}"
        );
        previous = delay;
    }
    k9::assert_equal!(previous, chrono::Duration::MAX);

    // The sum of all per-attempt delays must saturate, not overflow or go
    // negative, for both the max_age-aware and ignoring variants.
    for age in [
        chrono::Duration::zero(),
        chrono::Duration::try_days(1).expect("valid"),
    ] {
        assert!(config
            .compute_delay_based_on_age(u16::MAX, age)
            .map_or(true, |d| d >= chrono::Duration::zero()));
        assert!(
            config.compute_delay_based_on_age_ignoring_max_age(u16::MAX, age)
                >= chrono::Duration::zero()
        );
    }
}

#[test]
fn calc_due() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<2>(),
        max_retry_interval: None,
        max_age: Duration::from_secs(1024),
        ..Default::default()
    };

    assert_eq!(
        compute_schedule(&config),
        vec![2, 4, 8, 16, 32, 64, 128, 256, 512]
    );
}

#[test]
fn calc_due_capped() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<2>(),
        max_retry_interval: Some(NonZeroDuration::from_secs::<8>()),
        max_age: Duration::from_secs(128),
        ..Default::default()
    };

    assert_eq!(
        compute_schedule(&config),
        vec![2, 4, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8]
    );
}

#[test]
fn calc_due_defaults() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<{ 60 * 20 }>(),
        max_retry_interval: None,
        max_age: Duration::from_secs(86400),
        ..Default::default()
    };

    assert_eq!(
        compute_schedule(&config),
        vec![1200, 2400, 4800, 9600, 19200, 38400],
    );
}

/// Returns the number of retry attempts that fit within `age`, given the
/// configured backoff delays.
fn count_attempts(config: &QueueConfig, age: chrono::Duration) -> u16 {
    let mut elapsed = chrono::Duration::zero();
    let mut num_attempts = 0;
    loop {
        match elapsed.checked_add(&config.delay_for_attempt(num_attempts)) {
            Some(next) if next <= age => {
                elapsed = next;
                num_attempts += 1;
            }
            _ => return num_attempts,
        }
    }
}

#[test]
fn infer_num_attempts_matches_counting() {
    for (retry_interval, max_retry_interval) in [
        (NonZeroDuration::from_millis::<500>(), None),
        (
            NonZeroDuration::from_millis::<500>(),
            Some(NonZeroDuration::from_millis::<500>()),
        ),
        (
            NonZeroDuration::from_millis::<500>(),
            Some(NonZeroDuration::from_millis::<1500>()),
        ),
        (
            NonZeroDuration::from_secs::<1>(),
            Some(NonZeroDuration::from_secs::<1>()),
        ),
        (
            NonZeroDuration::from_secs::<2>(),
            Some(NonZeroDuration::from_secs::<8>()),
        ),
        (NonZeroDuration::from_secs::<7>(), None),
    ] {
        let config = QueueConfig {
            retry_interval,
            max_retry_interval,
            ..Default::default()
        };
        for age_millis in (0..3_600_000).step_by(250) {
            let age = chrono::Duration::try_milliseconds(age_millis).unwrap();
            k9::assert_equal!(
                config.infer_num_attempts(age),
                count_attempts(&config, age),
                "retry_interval={retry_interval:?} max_retry_interval={max_retry_interval:?} age={age}"
            );
        }
    }
}

#[test]
fn infer_num_attempts_saturates() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<1>(),
        max_retry_interval: Some(NonZeroDuration::from_secs::<1>()),
        max_age: Duration::MAX,
        ..Default::default()
    };
    k9::assert_equal!(config.infer_num_attempts(chrono::Duration::MAX), u16::MAX);
}

#[test]
fn sub_second_retry_interval() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_millis::<750>(),
        max_retry_interval: None,
        ..Default::default()
    };
    let delays: Vec<i64> = (0..4)
        .map(|attempt| config.delay_for_attempt(attempt).num_milliseconds())
        .collect();
    k9::assert_equal!(delays, vec![750, 1500, 3000, 6000]);

    // A message on its third attempt waited the second delay (1.5s) and
    // then the third (3s): 1.5s + 3s = 4.5s, so it is next due 4.5s after
    // creation.
    k9::assert_equal!(
        config
            .compute_delay_based_on_age_ignoring_max_age(3, chrono::Duration::zero())
            .num_milliseconds(),
        4500
    );
}

#[test]
fn unbounded_max_age() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<60>(),
        max_retry_interval: None,
        max_age: Duration::MAX,
        ..Default::default()
    };

    k9::assert_equal!(config.get_max_age(), chrono::Duration::MAX);
    // The delays are 60 * 2^n seconds. 47 of them sum to less than
    // chrono::Duration::MAX. Adding the 48th would overflow it.
    k9::assert_equal!(config.infer_num_attempts(chrono::Duration::MAX), 47);
}

#[test]
fn spool_in_delay() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<2>(),
        max_retry_interval: None,
        max_age: Duration::from_secs(256),
        ..Default::default()
    };

    let mut schedule = vec![];
    let mut age = 2;
    loop {
        let age_chrono = chrono::Duration::try_seconds(age).expect("age to be in range");
        let num_attempts = config.infer_num_attempts(age_chrono);
        match config.compute_delay_based_on_age(num_attempts, age_chrono) {
            Some(delay) => schedule.push((age, num_attempts, delay.num_seconds())),
            None => break,
        }
        age += 4;
    }

    assert_eq!(
        schedule,
        vec![
            (2, 1, 0),
            (6, 2, 0),
            (10, 2, 0),
            (14, 3, 0),
            (18, 3, 0),
            (22, 3, 0),
            (26, 3, 0),
            (30, 4, 0),
            (34, 4, 0),
            (38, 4, 0),
            (42, 4, 0),
            (46, 4, 0),
            (50, 4, 0),
            (54, 4, 0),
            (58, 4, 0),
            (62, 5, 0),
            (66, 5, 0),
            (70, 5, 0),
            (74, 5, 0),
            (78, 5, 0),
            (82, 5, 0),
            (86, 5, 0),
            (90, 5, 0),
            (94, 5, 0),
            (98, 5, 0),
            (102, 5, 0),
            (106, 5, 0),
            (110, 5, 0),
            (114, 5, 0),
            (118, 5, 0),
            (122, 5, 0),
            (126, 6, 0),
            (130, 6, 0),
            (134, 6, 0),
            (138, 6, 0),
            (142, 6, 0),
            (146, 6, 0),
            (150, 6, 0),
            (154, 6, 0),
            (158, 6, 0),
            (162, 6, 0),
            (166, 6, 0),
            (170, 6, 0),
            (174, 6, 0),
            (178, 6, 0),
            (182, 6, 0),
            (186, 6, 0),
            (190, 6, 0),
            (194, 6, 0),
            (198, 6, 0),
            (202, 6, 0),
            (206, 6, 0),
            (210, 6, 0),
            (214, 6, 0),
            (218, 6, 0),
            (222, 6, 0),
            (226, 6, 0),
            (230, 6, 0),
            (234, 6, 0),
            (238, 6, 0),
            (242, 6, 0),
            (246, 6, 0),
            (250, 6, 0),
            (254, 7, 0)
        ]
    );
}

#[test]
fn delay_until_next_retry() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<300>(),
        max_retry_interval: Some(NonZeroDuration::from_secs::<3600>()),
        ..Default::default()
    };

    // Retries are at 300s, 900s, 2100s, 4500s, 8100s and then hourly
    for (age, num_attempts, delay) in [
        (0, 0, 0),
        (299, 0, 0),
        (300, 1, 600),
        (899, 1, 1),
        (900, 2, 1200),
        (2_100, 3, 2400),
        (4_500, 4, 3600),
        (8_000, 4, 100),
        (8_100, 5, 3600),
        (83_000, 25, 700),
    ] {
        let age_chrono = chrono::Duration::try_seconds(age).unwrap();
        k9::assert_equal!(
            config.infer_num_attempts(age_chrono),
            num_attempts,
            "age={age}"
        );
        k9::assert_equal!(
            config
                .delay_until_next_retry(num_attempts, age_chrono)
                .num_seconds(),
            delay,
            "age={age}"
        );
    }
}

#[test]
fn bigger_delay() {
    let config = QueueConfig {
        retry_interval: NonZeroDuration::from_secs::<1200>(),
        max_retry_interval: None,
        max_age: Duration::from_secs(3 * 3600),
        ..Default::default()
    };

    let mut schedule = vec![];
    let mut age = 1200;
    loop {
        let age_chrono = chrono::Duration::try_seconds(age).expect("age to be in range");
        let num_attempts = config.infer_num_attempts(age_chrono);
        match config.compute_delay_based_on_age(num_attempts, age_chrono) {
            Some(delay) => schedule.push((age, num_attempts, delay.num_seconds())),
            None => break,
        }
        age += 1200;
    }

    assert_eq!(
        schedule,
        vec![
            (1200, 1, 0),
            (2400, 1, 0),
            (3600, 2, 0),
            (4800, 2, 0),
            (6000, 2, 0),
            (7200, 2, 0),
            (8400, 3, 0),
            (9600, 3, 0)
        ]
    );
}
