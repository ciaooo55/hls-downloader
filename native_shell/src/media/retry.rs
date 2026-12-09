//! One retry policy for every media fetch (manifests, segments, keys).
//!
//! VOD retries a few times with a short linear delay: a resumable download
//! loses nothing by failing. Live recording cannot resume what the window
//! dropped, so live policies back off exponentially within a time budget
//! scaled to the target duration, and an exhausted live segment is skipped
//! instead of ending the recording.

use std::time::{Duration, Instant};

const VOD_ATTEMPTS: u32 = 3;
const VOD_DELAY: Duration = Duration::from_millis(250);
const LIVE_MANIFEST_BASE: Duration = Duration::from_millis(250);
const LIVE_MANIFEST_MIN_BUDGET: f64 = 3.0;
const LIVE_MANIFEST_MAX_BUDGET: f64 = 90.0;
const LIVE_SEGMENT_MIN_BASE: f64 = 0.1;
const LIVE_SEGMENT_MIN_BUDGET: f64 = 1.0;
/// A live recording ends only after more than this many segments in a row
/// could not be fetched.
pub(crate) const MAX_CONSECUTIVE_SKIPS: usize = 10;
/// Slices of a cancellable wait; control words are polled between them.
const WAIT_SLICE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryPolicy {
    base: Duration,
    exponential: bool,
    max_retries: Option<u32>,
    budget: Option<Duration>,
}

impl RetryPolicy {
    /// VOD: 3 attempts, 250 ms × attempt between them.
    pub(crate) const fn vod() -> Self {
        Self {
            base: VOD_DELAY,
            exponential: false,
            max_retries: Some(VOD_ATTEMPTS - 1),
            budget: None,
        }
    }

    /// Live manifest reload: exponential from 250 ms within about 3 × target
    /// duration (at least 3 s, at most 90 s).
    pub(crate) fn live_manifest(target_duration: f64) -> Self {
        let budget = finite_or(target_duration, 6.0) * 3.0;
        Self {
            base: LIVE_MANIFEST_BASE,
            exponential: true,
            max_retries: None,
            budget: Some(Duration::from_secs_f64(
                budget.clamp(LIVE_MANIFEST_MIN_BUDGET, LIVE_MANIFEST_MAX_BUDGET),
            )),
        }
    }

    /// Live segment: exponential from target duration / 4 within about
    /// 2 × target duration.
    pub(crate) fn live_segment(target_duration: f64) -> Self {
        let td = finite_or(target_duration, 6.0);
        Self {
            base: Duration::from_secs_f64((td / 4.0).max(LIVE_SEGMENT_MIN_BASE)),
            exponential: true,
            max_retries: None,
            budget: Some(Duration::from_secs_f64(
                (td * 2.0).clamp(LIVE_SEGMENT_MIN_BUDGET, LIVE_MANIFEST_MAX_BUDGET),
            )),
        }
    }

    /// Fixed exponential schedule used by tests that count requests.
    #[cfg(test)]
    pub(crate) const fn exponential(base: Duration, max_retries: u32) -> Self {
        Self {
            base,
            exponential: true,
            max_retries: Some(max_retries),
            budget: None,
        }
    }

    /// Live policies skip a segment that stays unavailable.
    pub(crate) fn skips_exhausted_segments(&self) -> bool {
        self.budget.is_some()
    }

    pub(crate) fn start(self) -> Retry {
        Retry {
            policy: self,
            retries: 0,
            started: Instant::now(),
        }
    }
}

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

/// One operation's progress through its policy.
pub(crate) struct Retry {
    policy: RetryPolicy,
    retries: u32,
    started: Instant,
}

impl Retry {
    /// The delay before the next attempt, or `None` when the policy is spent.
    pub(crate) fn next_delay(&mut self) -> Option<Duration> {
        let policy = self.policy;
        if policy.max_retries.is_some_and(|max| self.retries >= max) {
            return None;
        }
        let mut delay = if policy.exponential {
            policy.base.saturating_mul(1u32 << self.retries.min(16))
        } else {
            policy.base.saturating_mul(self.retries.saturating_add(1))
        };
        if let Some(budget) = policy.budget {
            let remaining = budget.saturating_sub(self.started.elapsed());
            if remaining.is_zero() {
                return None;
            }
            delay = delay.min(remaining);
        }
        self.retries += 1;
        Some(delay)
    }

    /// Retries taken so far.
    pub(crate) fn retries(&self) -> u32 {
        self.retries
    }
}

/// Sleeps `delay`, calling `check` between short slices so a control word
/// (pause, cancel, finish) ends the wait at once.
pub(crate) fn sleep_checked<E>(
    delay: Duration,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    let deadline = Instant::now() + delay;
    loop {
        check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(WAIT_SLICE));
    }
}

/// A segment fetch that failed after its retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SegmentError {
    /// Stops the task: a control word, a policy refusal, a disk error, or any
    /// VOD failure.
    Fatal(String),
    /// A live segment that stayed unavailable for its whole budget; the
    /// recording leaves a gap and continues.
    Skippable(String),
}

impl SegmentError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Fatal(message) | Self::Skippable(message) => message,
        }
    }
}

impl std::fmt::Display for SegmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl From<String> for SegmentError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

impl From<SegmentError> for String {
    fn from(error: SegmentError) -> Self {
        match error {
            SegmentError::Fatal(message) | SegmentError::Skippable(message) => message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vod_is_three_linear_attempts() {
        let mut retry = RetryPolicy::vod().start();
        assert_eq!(retry.next_delay(), Some(Duration::from_millis(250)));
        assert_eq!(retry.next_delay(), Some(Duration::from_millis(500)));
        assert_eq!(retry.next_delay(), None);
        assert!(!RetryPolicy::vod().skips_exhausted_segments());
    }

    #[test]
    fn live_policies_back_off_within_budget() {
        let mut retry = RetryPolicy::live_manifest(2.0).start();
        assert_eq!(retry.next_delay(), Some(Duration::from_millis(250)));
        assert_eq!(retry.next_delay(), Some(Duration::from_millis(500)));
        assert_eq!(retry.next_delay(), Some(Duration::from_millis(1000)));
        // Budget is 3 s for a 2 s target; the next delay is capped by what is left.
        assert!(retry
            .next_delay()
            .is_some_and(|delay| delay <= Duration::from_secs(3)));
        assert_eq!(
            RetryPolicy::live_manifest(60.0).budget,
            Some(Duration::from_secs(90))
        );
        let segment = RetryPolicy::live_segment(4.0);
        assert_eq!(segment.base, Duration::from_secs(1));
        assert_eq!(segment.budget, Some(Duration::from_secs(8)));
        assert!(segment.skips_exhausted_segments());
    }
}
