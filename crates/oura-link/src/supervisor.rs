//! Retry a whole ring session (connect → auth → drain) when the link fails.
//!
//! A sync can fail for reasons a fresh connection fixes: the ring was out of range,
//! the link dropped mid-batch, a GATT write stalled. The drain checkpoints its cursor
//! after every batch, so a retry resumes where the last attempt stopped instead of
//! starting over. [`retry`] runs the attempts with exponential backoff and one
//! overall deadline, and gives up at once on errors a retry cannot fix (a wrong key,
//! a storage failure).
//!
//! It is generic over the attempt's error type, so callers that wrap
//! [`crate::Error`] (e.g. in `anyhow`) keep their context and decide which errors are
//! transient with their own classifier; [`crate::Error::is_transient`] is the
//! default for this crate's errors.

use std::future::Future;
use std::time::Duration;

use crate::error::Error;

/// How many times to try, how long to wait between tries, and when to stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first (at least 1).
    pub max_attempts: u32,
    /// Wait before the second attempt; doubled after each failure.
    pub initial_backoff: Duration,
    /// Upper bound on one wait.
    pub max_backoff: Duration,
    /// Bound on the whole job: attempts and waits together. An attempt still
    /// running when it passes is abandoned with [`Error::Timeout`].
    pub deadline: Duration,
}

impl Default for RetryPolicy {
    /// Five attempts, 5 s → 10 s → 20 s → 40 s apart, and 30 minutes overall:
    /// enough for a first full-history drain, and short enough that a scheduled
    /// job never overlaps the next one.
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(60),
            deadline: Duration::from_secs(30 * 60),
        }
    }
}

impl RetryPolicy {
    /// A policy that runs exactly one attempt (still bounded by `deadline`).
    pub fn once(deadline: Duration) -> Self {
        Self {
            max_attempts: 1,
            deadline,
            ..Self::default()
        }
    }

    /// The wait after the `failed`-th failed attempt (1-based).
    pub fn backoff(&self, failed: u32) -> Duration {
        let factor = 1u32.checked_shl(failed.saturating_sub(1)).unwrap_or(u32::MAX);
        self.initial_backoff
            .checked_mul(factor)
            .unwrap_or(self.max_backoff)
            .min(self.max_backoff)
    }
}

/// What [`retry`] tells the caller before it waits for the next attempt.
#[derive(Debug)]
pub struct RetryNotice<'a, E> {
    /// The attempt that just failed (1-based).
    pub attempt: u32,
    pub max_attempts: u32,
    pub error: &'a E,
    /// How long it waits before the next attempt.
    pub wait: Duration,
}

/// Run `attempt` until it succeeds, fails with an error `is_transient` rejects, runs
/// out of attempts, or the policy's deadline passes. Returns the last error.
///
/// `attempt` receives the 1-based attempt number. It must leave the link closed on
/// failure (disconnect before returning), so the next attempt starts clean.
pub async fn retry<T, E, F, Fut>(
    policy: &RetryPolicy,
    is_transient: impl Fn(&E) -> bool,
    mut on_retry: impl FnMut(&RetryNotice<'_, E>),
    mut attempt: F,
) -> Result<T, E>
where
    E: From<Error>,
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let started = tokio::time::Instant::now();
    let deadline = started + policy.deadline;
    let max_attempts = policy.max_attempts.max(1);
    let out_of_time = || {
        E::from(Error::Timeout {
            operation: "the sync job (all attempts)",
            seconds: policy.deadline.as_secs(),
        })
    };

    let mut n = 1;
    loop {
        let result = match tokio::time::timeout_at(deadline, attempt(n)).await {
            Ok(result) => result,
            Err(_) => return Err(out_of_time()),
        };
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if n >= max_attempts || !is_transient(&error) {
            return Err(error);
        }
        let wait = policy.backoff(n);
        if tokio::time::Instant::now() + wait >= deadline {
            // The next attempt could not start before the deadline: report the
            // real failure rather than a timeout.
            return Err(error);
        }
        on_retry(&RetryNotice {
            attempt: n,
            max_attempts,
            error: &error,
            wait,
        });
        tracing::info!(attempt = n, ?wait, "ring session failed; retrying");
        tokio::time::sleep(wait).await;
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 4,
            initial_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(12),
            deadline: Duration::from_secs(600),
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let p = policy();
        assert_eq!(p.backoff(1), Duration::from_secs(5));
        assert_eq!(p.backoff(2), Duration::from_secs(10));
        assert_eq!(p.backoff(3), Duration::from_secs(12));
        assert_eq!(p.backoff(40), Duration::from_secs(12), "no overflow");
    }

    #[tokio::test(start_paused = true)]
    async fn retries_transient_failures_then_succeeds() {
        let waits = RefCell::new(Vec::new());
        let began = tokio::time::Instant::now();
        let result: Result<u32, Error> = retry(
            &policy(),
            Error::is_transient,
            |notice| waits.borrow_mut().push((notice.attempt, notice.wait)),
            |n| async move {
                match n {
                    1 => Err(Error::DeviceNotFound),
                    2 => Err(Error::LinkLost("no summary".into())),
                    _ => Ok(n),
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), 3);
        assert_eq!(
            *waits.borrow(),
            vec![(1, Duration::from_secs(5)), (2, Duration::from_secs(10))]
        );
        assert_eq!(began.elapsed(), Duration::from_secs(15));
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_a_wrong_key() {
        let attempts = RefCell::new(0);
        let result: Result<(), Error> = retry(&policy(), Error::is_transient, |_| {}, |_| {
            *attempts.borrow_mut() += 1;
            async { Err(Error::Auth("ring rejected the key".into())) }
        })
        .await;
        assert!(matches!(result, Err(Error::Auth(_))));
        assert_eq!(*attempts.borrow(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_max_attempts_with_the_last_error() {
        let attempts = RefCell::new(0);
        let result: Result<(), Error> = retry(&policy(), Error::is_transient, |_| {}, |n| {
            *attempts.borrow_mut() += 1;
            async move { Err(Error::Ble(format!("attempt {n}"))) }
        })
        .await;
        assert!(matches!(result, Err(Error::Ble(ref m)) if m == "attempt 4"));
        assert_eq!(*attempts.borrow(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_abandons_a_hung_attempt() {
        let p = RetryPolicy {
            deadline: Duration::from_secs(90),
            ..policy()
        };
        let began = tokio::time::Instant::now();
        let result: Result<(), Error> = retry(&p, Error::is_transient, |_| {}, |_| {
            std::future::pending::<Result<(), Error>>()
        })
        .await;
        assert!(matches!(result, Err(Error::Timeout { seconds: 90, .. })));
        assert_eq!(began.elapsed(), Duration::from_secs(90));
    }

    #[tokio::test(start_paused = true)]
    async fn stops_when_the_next_wait_would_pass_the_deadline() {
        let p = RetryPolicy {
            deadline: Duration::from_secs(8),
            ..policy()
        };
        let attempts = RefCell::new(0);
        let result: Result<(), Error> = retry(&p, Error::is_transient, |_| {}, |_| {
            *attempts.borrow_mut() += 1;
            async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                Err(Error::DeviceNotFound)
            }
        })
        .await;
        // 4 s attempt + 5 s wait > 8 s: report the real error after one attempt.
        assert!(matches!(result, Err(Error::DeviceNotFound)));
        assert_eq!(*attempts.borrow(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn works_with_anyhow_style_wrapped_errors() {
        // Callers that wrap Error keep their own type and classifier.
        #[derive(Debug)]
        struct Wrapped(Error);
        impl From<Error> for Wrapped {
            fn from(e: Error) -> Self {
                Wrapped(e)
            }
        }
        let result: Result<u8, Wrapped> = retry(
            &policy(),
            |w: &Wrapped| w.0.is_transient(),
            |_| {},
            |n| async move {
                if n == 1 {
                    Err(Wrapped(Error::ConnectTimeout))
                } else {
                    Ok(9)
                }
            },
        )
        .await;
        assert_eq!(result.unwrap(), 9);
    }
}
