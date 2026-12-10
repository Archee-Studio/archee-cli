//! Device sign-in polling and profile verification retries.

#[cfg(test)]
mod test_retry;

use std::time::Duration;

use crate::api::ApiError;
use crate::models::LoginTokens;
use crate::output::{CliError, EXIT_AUTH};

/// One answer to "has the person approved this code yet?".
#[derive(PartialEq, Eq)]
pub(crate) enum Poll {
    Pending,
    Approved(LoginTokens),
    SlowDown,
    /// The server refuses this sign-in for good (the account is gone or access is withheld).
    Denied(String),
    /// The code ran out, or was already used; a new one is needed.
    Expired,
    /// A network or server hiccup: worth another try, but not forever.
    Transient(String),
}

impl Poll {
    /// An approval requires a usable token.
    pub(crate) fn from_reply(reply: Result<LoginTokens, ApiError>) -> Self {
        match reply {
            Ok(tokens) => Poll::Approved(tokens),
            Err(ApiError::OAuth { code, .. }) if code == "authorization_pending" => Poll::Pending,
            Err(ApiError::OAuth { code, .. }) if code == "slow_down" => Poll::SlowDown,
            Err(ApiError::OAuth { code, .. }) if code == "expired_token" => Poll::Expired,
            Err(ApiError::Status { status: 404, .. }) => Poll::Expired,
            Err(ApiError::Status {
                status: 401 | 403,
                detail,
            }) => Poll::Denied(detail),
            Err(error) if error.is_transient() => Poll::Transient(error.to_string()),
            // Any other 4xx will not clear up.
            Err(error) => Poll::Denied(error.to_string()),
        }
    }
}

/// Where poll answers come from; a fake stands in for the server in tests.
pub(crate) trait PollSource {
    async fn poll(&self) -> Poll;
}

/// Pacing of the loop. Tests shrink it; sign-in uses [`Pacing::new`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pacing {
    pub(crate) interval: Duration,
    pub(crate) backoff_base: Duration,
    pub(crate) backoff_max: Duration,
    /// Failures in a row before the sign-in stops; a pending answer resets the count.
    pub(crate) max_transient: u32,
}

impl Pacing {
    pub(crate) fn new(interval_s: u64) -> Self {
        Self {
            interval: Duration::from_secs(interval_s.max(1)),
            backoff_base: Duration::from_secs(2),
            backoff_max: Duration::from_secs(30),
            max_transient: 5,
        }
    }

    fn backoff(&self, failures: u32) -> Duration {
        let factor = 2u32.saturating_pow(failures.saturating_sub(1));
        self.backoff_base
            .saturating_mul(factor)
            .min(self.backoff_max)
    }
}

/// Tries before a token the server just issued is reported as unchecked.
const CHECK_TRIES: u32 = 3;

/// A lost profile reply should not discard a granted sign-in.
pub(crate) async fn retry_transient<T, F, Fut>(mut check: F) -> Result<T, ApiError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ApiError>>,
{
    let mut tries = 1;
    loop {
        match check().await {
            Err(error) if error.is_transient() && tries < CHECK_TRIES => {
                tokio::time::sleep(Duration::from_secs(u64::from(tries))).await;
                tries += 1;
            }
            other => return other,
        }
    }
}

/// Poll until approved, refused, expired or too many hiccups in a row.
pub(crate) async fn wait_for_approval(
    source: &impl PollSource,
    mut pacing: Pacing,
) -> Result<LoginTokens, CliError> {
    let mut failures = 0;
    let mut delay = pacing.interval;
    loop {
        tokio::time::sleep(delay).await;
        match source.poll().await {
            Poll::Approved(token) => return Ok(token),
            Poll::SlowDown => {
                pacing.interval = pacing.interval.saturating_add(Duration::from_secs(5));
                delay = pacing.interval;
            }
            Poll::Pending => {
                failures = 0;
                delay = pacing.interval;
            }
            Poll::Transient(reason) => {
                failures += 1;
                if failures >= pacing.max_transient {
                    return Err(CliError::new(
                        "network",
                        format!("sign-in stopped after {failures} failed checks: {reason}"),
                    )
                    .next("check the connection and ARCHEE_URL, then run `archee login`"));
                }
                delay = pacing.backoff(failures).max(pacing.interval);
            }
            Poll::Denied(reason) => {
                return Err(
                    CliError::new("unauthorized", format!("sign-in refused: {reason}"))
                        .next("sign in on the website, then run `archee login` again")
                        .exit(EXIT_AUTH),
                );
            }
            Poll::Expired => {
                return Err(CliError::new(
                    "expired",
                    "the sign-in code expired or was already used",
                )
                .next("run `archee login` for a new code"));
            }
        }
    }
}
