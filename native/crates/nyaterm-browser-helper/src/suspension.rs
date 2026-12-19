//! Time-injected suspension policy. A request never counts as confirmation.
use std::time::{Duration, Instant};

#[cfg(windows)]
pub(crate) mod platform;

const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Suspend(u64),
    Resume,
    Inspect,
}

struct Pending {
    token: u64,
    epoch: u64,
    deadline: Instant,
    timed_out: bool,
}

#[derive(Default)]
pub(crate) struct State {
    desired: bool,
    epoch: u64,
    serial: u64,
    attempts: u8,
    pending: Option<Pending>,
    retry: Option<Instant>,
    resume: bool,
    closed: bool,
}

impl State {
    pub(crate) fn desire(&mut self, suspended: bool, now: Instant) {
        if self.closed || self.desired == suspended {
            return;
        }
        self.desired = suspended;
        self.epoch = self.epoch.wrapping_add(1);
        self.attempts = 0;
        self.retry = suspended.then_some(now);
        self.resume = !suspended;
    }

    pub(crate) fn activity(&mut self, now: Instant) {
        if !self.closed && self.desired && self.attempts < 3 {
            // Navigate can resume a hidden view. Do not reset the hidden episode's
            // retry budget: a page that continually navigates must stay bounded.
            self.retry.get_or_insert(now);
        }
    }

    pub(crate) fn next(&mut self, now: Instant) -> Option<Action> {
        if self.closed {
            return None;
        }
        if self.resume {
            self.resume = false;
            return Some(Action::Resume);
        }
        if let Some(pending) = &mut self.pending {
            if !pending.timed_out && now >= pending.deadline {
                pending.timed_out = true;
                self.retry = None;
                if pending.epoch == self.epoch {
                    // Navigation activity cannot reopen the timed-out episode.
                    // An older request must not consume a new episode's budget.
                    self.attempts = 3;
                }
                // Keep the token until the callback arrives. Retrying now could
                // overlap an operation still executing in WebView2.
                return Some(Action::Inspect);
            }
            return None;
        }
        if self.desired && self.attempts < 3 && self.retry.is_some_and(|at| now >= at) {
            self.retry = None;
            self.attempts += 1;
            self.serial = self.serial.wrapping_add(1);
            self.pending = Some(Pending {
                token: self.serial,
                epoch: self.epoch,
                deadline: now + TIMEOUT,
                timed_out: false,
            });
            return Some(Action::Suspend(self.serial));
        }
        None
    }

    pub(crate) fn completed(&mut self, token: u64, confirmed: Option<bool>, now: Instant) {
        if self.closed
            || !self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.token == token)
        {
            return;
        }
        let pending = self.pending.take().expect("matching request");
        if !self.desired {
            // A successful callback may arrive after an earlier Resume. Always
            // reconcile on the STA, even when the old visibility epoch expired.
            self.resume = true;
        } else if confirmed == Some(true) {
            self.retry = None;
        } else if pending.epoch != self.epoch {
            self.retry = Some(now);
        } else if pending.timed_out {
            self.retry = None;
        } else if self.attempts < 3 {
            let delay = if self.attempts == 1 {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(1)
            };
            self.retry = Some(now + delay);
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        if let Some(pending) = &self.pending {
            return (!pending.timed_out).then_some(pending.deadline);
        }
        self.retry
    }

    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.pending = None;
        self.retry = None;
        self.resume = false;
    }
}

#[cfg(test)]
mod tests {
    use crate::suspension::{Action, State};
    use std::time::{Duration, Instant};

    fn request(state: &mut State, now: Instant) -> u64 {
        match state.next(now).unwrap() {
            Action::Suspend(token) => token,
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn failed_requests_retry_twice_then_stop_until_a_new_hidden_episode() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let first = request(&mut state, now);
        state.completed(first, Some(false), now);
        state.activity(now);
        assert_eq!(state.deadline(), Some(now + Duration::from_millis(200)));
        assert_eq!(state.next(now), None);
        let second_at = now + Duration::from_millis(200);
        let second = request(&mut state, second_at);
        state.completed(second, None, second_at);
        let third_at = second_at + Duration::from_secs(1);
        let third = request(&mut state, third_at);
        state.completed(third, Some(false), third_at);
        state.activity(third_at);
        assert_eq!(state.deadline(), None);
        assert_eq!(state.next(third_at + Duration::from_secs(10)), None);
    }

    #[test]
    fn only_observed_suspension_ends_retries_and_navigation_can_resume_hidden_pages() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let token = request(&mut state, now);
        state.completed(token, Some(true), now);
        assert_eq!(state.deadline(), None);
        state.activity(now);
        assert!(matches!(state.next(now), Some(Action::Suspend(_))));
    }

    #[test]
    fn showing_during_suspend_resumes_again_when_the_late_completion_arrives() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let token = request(&mut state, now);
        state.desire(false, now);
        assert_eq!(state.next(now), Some(Action::Resume));
        state.completed(token, Some(true), now);
        assert_eq!(state.next(now), Some(Action::Resume));
        assert_eq!(state.next(now), None);
    }

    #[test]
    fn hide_show_hide_never_overlaps_requests_and_old_completion_uses_current_intent() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let token = request(&mut state, now);
        state.desire(false, now);
        assert_eq!(state.next(now), Some(Action::Resume));
        state.desire(true, now);
        assert_eq!(state.next(now), None);
        state.completed(token, Some(false), now);
        assert_ne!(request(&mut state, now), token);
    }

    #[test]
    fn timeout_inspects_without_launching_an_overlapping_request_and_close_ignores_callbacks() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let token = request(&mut state, now);
        let later = now + Duration::from_secs(2);
        assert_eq!(state.next(later), Some(Action::Inspect));
        assert_eq!(state.deadline(), None);
        assert_eq!(state.next(later), None);
        state.completed(token, Some(false), later);
        assert_eq!(state.next(later), None);
        state.desire(false, later);
        state.desire(true, later);
        let next = request(&mut state, later);
        state.close();
        state.completed(next, Some(true), later);
        assert_eq!(state.next(later), None);
        assert_eq!(state.deadline(), None);
    }

    #[test]
    fn timed_out_episode_stays_stopped_after_navigation_and_late_failure() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let token = request(&mut state, now);
        let later = now + Duration::from_secs(2);
        assert_eq!(state.next(later), Some(Action::Inspect));
        state.activity(later);
        assert_eq!(state.deadline(), None);
        state.completed(token, Some(false), later);
        state.activity(later);
        assert_eq!(state.next(later), None);
        assert_eq!(state.deadline(), None);
        state.desire(false, later);
        state.desire(true, later);
        assert_ne!(request(&mut state, later), token);
    }

    #[test]
    fn an_old_request_timing_out_preserves_the_new_hidden_episodes_retry_budget() {
        let now = Instant::now();
        let mut state = State::default();
        state.desire(true, now);
        let old = request(&mut state, now);
        state.desire(false, now);
        assert_eq!(state.next(now), Some(Action::Resume));
        state.desire(true, now);
        let later = now + Duration::from_secs(2);
        assert_eq!(state.next(later), Some(Action::Inspect));
        state.activity(later);
        assert_eq!(state.next(later), None);
        state.completed(old, Some(false), later);
        let current = request(&mut state, later);
        state.completed(current, Some(false), later);
        let retry_at = later + Duration::from_millis(200);
        assert_eq!(state.deadline(), Some(retry_at));
        assert_ne!(request(&mut state, retry_at), current);
    }
}
