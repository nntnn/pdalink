use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryPolicy {
    Manual,
    AutoConnect,
}

impl RetryPolicy {
    /// The number of consecutive failed attempts, including the attempt just completed.
    pub fn next_delay(self, failures: u32) -> Option<Duration> {
        let exponent = failures.saturating_sub(1);
        let seconds = match self {
            Self::Manual if failures >= 4 => return None,
            Self::Manual => 1 << exponent,
            Self::AutoConnect => [2, 5, 10, 15, 30, 45][exponent.min(5) as usize],
        };
        Some(Duration::from_secs(seconds))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum AttemptError<E> {
    Transient(E),
    Permanent(E),
}

#[derive(Debug, Eq, PartialEq)]
pub enum RetryError<E> {
    Cancelled,
    Exhausted(E),
    Permanent(E),
}

/// Run network attempts serially. Cancellation interrupts an attempt or its backoff.
pub async fn retry<T, E, Operation, Attempt>(
    policy: RetryPolicy,
    cancel: &CancellationToken,
    mut operation: Operation,
) -> Result<T, RetryError<E>>
where
    Operation: FnMut() -> Attempt,
    Attempt: Future<Output = Result<T, AttemptError<E>>>,
{
    let mut failures: u32 = 0;
    loop {
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(RetryError::Cancelled),
            result = async { operation().await } => result,
        };
        let reason = match result {
            Ok(value) => return Ok(value),
            Err(AttemptError::Permanent(reason)) => return Err(RetryError::Permanent(reason)),
            Err(AttemptError::Transient(reason)) => reason,
        };
        failures = failures.saturating_add(1);
        let Some(delay) = policy.next_delay(failures) else {
            return Err(RetryError::Exhausted(reason));
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(RetryError::Cancelled),
            () = tokio::time::sleep(delay) => {}
        }
    }
}
