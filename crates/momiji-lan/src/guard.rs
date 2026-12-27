// SPDX-License-Identifier: Apache-2.0

//! How often the code may be tried. Both directions count: an attacker can connect to us, and
//! can also announce false peers so that we connect to them. An attempt that is still running
//! counts as a failure until it ends, so parallel attempts do not pass the limit.

use std::time::{Duration, Instant};

pub const FAILURES_BEFORE_PAUSE: u32 = 5;
pub const PAUSE: Duration = Duration::from_secs(60);
pub const FAILURES_BEFORE_STOP: u32 = 20;

#[derive(Debug, Default)]
pub struct AttemptGuard {
    running: u32,
    recent: u32,
    total: u32,
    paused_until: Option<Instant>,
}

impl AttemptGuard {
    fn ready(&self, now: Instant) -> bool {
        self.paused_for(now).is_none()
            && self.recent + self.running < FAILURES_BEFORE_PAUSE
            && self.total + self.running < FAILURES_BEFORE_STOP
    }

    /// Whether an attempt can begin now or when a running one has ended.
    pub fn open(&self, now: Instant) -> bool {
        self.paused_for(now).is_none() && !self.exhausted()
    }

    /// Reserves one attempt, or refuses it.
    pub fn begin(&mut self, now: Instant) -> bool {
        let ready = self.ready(now);
        self.running += u32::from(ready);
        ready
    }

    /// The attempt ended without a guess (a success, or a connection that broke before).
    pub fn release(&mut self) {
        self.running = self.running.saturating_sub(1);
    }

    /// The attempt was a wrong guess.
    pub fn fail(&mut self, now: Instant) {
        self.release();
        self.recent += 1;
        self.total += 1;
        if self.recent >= FAILURES_BEFORE_PAUSE {
            self.recent = 0;
            self.paused_until = Some(now + PAUSE);
        }
    }

    pub fn paused_for(&self, now: Instant) -> Option<Duration> {
        self.paused_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|left| !left.is_zero())
    }

    #[cfg(test)]
    pub fn total(&self) -> u32 {
        self.total
    }

    pub fn exhausted(&self) -> bool {
        self.total >= FAILURES_BEFORE_STOP
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_failures_pause_and_twenty_stop() {
        let mut guard = AttemptGuard::default();
        let mut now = Instant::now();
        for round in 1..=4 {
            for _ in 0..FAILURES_BEFORE_PAUSE {
                assert!(guard.begin(now));
                guard.fail(now);
            }
            assert!(!guard.begin(now), "paused after round {round}");
            assert!(!guard.begin(now + PAUSE - Duration::from_millis(1)));
            assert_eq!(guard.exhausted(), round == 4);
            now += PAUSE;
        }
        assert!(!guard.begin(now + PAUSE * 100), "stopped for good");
    }

    #[test]
    fn running_attempts_count_before_they_fail() {
        let mut guard = AttemptGuard::default();
        let now = Instant::now();
        let begun = (0..50).filter(|_| guard.begin(now)).count();
        assert_eq!(begun, FAILURES_BEFORE_PAUSE as usize);
        guard.release();
        assert!(guard.begin(now));
        assert!(!guard.begin(now));
    }

    #[test]
    fn a_success_does_not_clear_failures() {
        let mut guard = AttemptGuard::default();
        let now = Instant::now();
        for _ in 0..4 {
            assert!(guard.begin(now));
            guard.fail(now);
        }
        assert!(guard.begin(now));
        guard.release();
        assert!(guard.begin(now));
        guard.fail(now);
        assert!(!guard.begin(now));
    }
}
