//! Exponential backoff with jitter.
//!
//! rathole 0.5.0 relied on the (now unmaintained) `backoff` crate. This module
//! reimplements the parts that were used, with the same algorithm and the same
//! defaults, so that retry timing is unchanged.

use std::future::Future;
use std::time::{Duration, Instant};

const DEFAULT_INITIAL_INTERVAL_MILLIS: u64 = 500;
const DEFAULT_RANDOMIZATION_FACTOR: f64 = 0.5;
const DEFAULT_MULTIPLIER: f64 = 1.5;
const DEFAULT_MAX_INTERVAL_MILLIS: u64 = 60_000;
const DEFAULT_MAX_ELAPSED_TIME_MILLIS: u64 = 900_000;

#[derive(Debug, Clone)]
pub struct ExponentialBackoff {
    /// The current retry interval
    pub current_interval: Duration,
    /// The initial retry interval
    pub initial_interval: Duration,
    /// The randomization factor to use for creating a range around the retry interval.
    ///
    /// A randomization factor of 0.5 results in a random period ranging between 50% below and 50%
    /// above the retry interval.
    pub randomization_factor: f64,
    /// The value to multiply the current interval with for each retry attempt
    pub multiplier: f64,
    /// The maximum value of the back off period. Once the retry interval reaches this
    /// value it stops increasing.
    pub max_interval: Duration,
    /// The time of the creation or of the last reset
    pub start_time: Instant,
    /// The maximum elapsed time after instantiating or resetting, after which
    /// `next_backoff` returns `None`. `None` means never give up.
    pub max_elapsed_time: Option<Duration>,
}

impl Default for ExponentialBackoff {
    fn default() -> ExponentialBackoff {
        ExponentialBackoff {
            current_interval: Duration::from_millis(DEFAULT_INITIAL_INTERVAL_MILLIS),
            initial_interval: Duration::from_millis(DEFAULT_INITIAL_INTERVAL_MILLIS),
            randomization_factor: DEFAULT_RANDOMIZATION_FACTOR,
            multiplier: DEFAULT_MULTIPLIER,
            max_interval: Duration::from_millis(DEFAULT_MAX_INTERVAL_MILLIS),
            start_time: Instant::now(),
            max_elapsed_time: Some(Duration::from_millis(DEFAULT_MAX_ELAPSED_TIME_MILLIS)),
        }
    }
}

impl ExponentialBackoff {
    /// Reset the interval back to the initial retry interval and restart the timer
    pub fn reset(&mut self) {
        self.current_interval = self.initial_interval;
        self.start_time = Instant::now();
    }

    /// The duration to wait before the next retry, or `None` to give up
    pub fn next_backoff(&mut self) -> Option<Duration> {
        let elapsed_time = self.start_time.elapsed();

        match self.max_elapsed_time {
            Some(v) if elapsed_time > v => None,
            _ => {
                let random = rand::random::<f64>();
                let randomized_interval = Self::get_random_value_from_interval(
                    self.randomization_factor,
                    random,
                    self.current_interval,
                );
                self.current_interval = self.increment_current_interval();

                if let Some(max_elapsed_time) = self.max_elapsed_time {
                    if elapsed_time + randomized_interval <= max_elapsed_time {
                        Some(randomized_interval)
                    } else {
                        None
                    }
                } else {
                    Some(randomized_interval)
                }
            }
        }
    }

    fn get_random_value_from_interval(
        randomization_factor: f64,
        random: f64,
        current_interval: Duration,
    ) -> Duration {
        let current_interval_nanos = current_interval.as_nanos() as f64;

        let delta = randomization_factor * current_interval_nanos;
        let min_interval = current_interval_nanos - delta;
        let max_interval = current_interval_nanos + delta;
        // Get a random value from the range [min_interval, max_interval].
        // The formula used below has a +1 because if the min_interval is 1 and the max_interval is 3 then
        // we want a 33% chance for selecting either 1, 2 or 3.
        let diff = max_interval - min_interval;
        let nanos = min_interval + (random * (diff + 1.0));
        Duration::from_nanos(nanos as u64)
    }

    fn increment_current_interval(&self) -> Duration {
        let current_interval_nanos = self.current_interval.as_nanos() as f64;
        let max_interval_nanos = self.max_interval.as_nanos() as f64;
        // Check for overflow, if overflow is detected set the current interval to the max interval.
        if current_interval_nanos >= max_interval_nanos / self.multiplier {
            self.max_interval
        } else {
            Duration::from_nanos((current_interval_nanos * self.multiplier) as u64)
        }
    }
}

/// Retry `operation` until it succeeds or `backoff` gives up, in which case
/// the last error is returned. `notify` is called before every sleep.
pub async fn retry_notify<I, E, F, Fut, N>(
    mut backoff: ExponentialBackoff,
    mut operation: F,
    mut notify: N,
) -> Result<I, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<I, E>>,
    N: FnMut(E, Duration),
{
    loop {
        match operation().await {
            Ok(v) => return Ok(v),
            Err(err) => match backoff.next_backoff() {
                Some(duration) => {
                    notify(err, duration);
                    tokio::time::sleep(duration).await;
                }
                None => return Err(err),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_random_value_from_interval() {
        let f = ExponentialBackoff::get_random_value_from_interval;
        // 33% chance of being 1.
        assert_eq!(
            f(0.5, 0.0, Duration::from_nanos(2)),
            Duration::from_nanos(1)
        );
        assert_eq!(
            f(0.5, 0.33, Duration::from_nanos(2)),
            Duration::from_nanos(1)
        );
        // 33% chance of being 2.
        assert_eq!(
            f(0.5, 0.34, Duration::from_nanos(2)),
            Duration::from_nanos(2)
        );
        assert_eq!(
            f(0.5, 0.66, Duration::from_nanos(2)),
            Duration::from_nanos(2)
        );
        // 33% chance of being 3.
        assert_eq!(
            f(0.5, 0.67, Duration::from_nanos(2)),
            Duration::from_nanos(3)
        );
        assert_eq!(
            f(0.5, 0.99, Duration::from_nanos(2)),
            Duration::from_nanos(3)
        );
    }

    #[test]
    fn test_interval_growth_and_reset() {
        let mut b = ExponentialBackoff {
            initial_interval: Duration::from_millis(500),
            current_interval: Duration::from_millis(500),
            randomization_factor: 0.0,
            multiplier: 2.0,
            max_interval: Duration::from_secs(3),
            max_elapsed_time: None,
            ..Default::default()
        };

        for expected in [500, 1000, 2000, 3000, 3000] {
            assert_eq!(b.next_backoff(), Some(Duration::from_millis(expected)));
        }

        b.reset();
        assert_eq!(b.next_backoff(), Some(Duration::from_millis(500)));
    }

    #[test]
    fn test_max_elapsed_time() {
        let mut b = ExponentialBackoff {
            start_time: Instant::now() - Duration::from_secs(1000),
            ..Default::default()
        };
        assert_eq!(b.next_backoff(), None);
    }

    #[tokio::test]
    async fn test_retry_notify() {
        let b = ExponentialBackoff {
            initial_interval: Duration::from_millis(1),
            current_interval: Duration::from_millis(1),
            max_interval: Duration::from_millis(2),
            ..Default::default()
        };
        let mut attempts = 0;
        let mut notified = 0;
        let r: Result<u32, &str> = retry_notify(
            b,
            || {
                attempts += 1;
                let n = attempts;
                async move { if n < 3 { Err("fail") } else { Ok(n) } }
            },
            |_, _| notified += 1,
        )
        .await;
        assert_eq!(r, Ok(3));
        assert_eq!(notified, 2);
    }
}
