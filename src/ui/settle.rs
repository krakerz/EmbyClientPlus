//! When work for a page may run: after its slide, never during it (GTK-free, so it's unit-tested).

use std::time::{Duration, Instant};

/// How long a slide may hold work back before the safety net runs it anyway.
pub(super) const SAFETY_NET: Duration = Duration::from_secs(1);

/// What a safety-net timer should do when it fires.
#[derive(Debug, PartialEq)]
pub(super) enum Deadline<J> {
    Run(Vec<J>),
    /// A newer slide started after the timer was armed: wait out the rest of
    /// its own second instead of running work mid-slide.
    Rearm(Duration),
}

pub(super) struct Settle<J> {
    /// A transition involving the page runs.
    busy: bool,
    /// A safety-net timer is pending.
    armed: bool,
    /// The latest `showing`/`hiding`.
    since: Option<Instant>,
    /// First-queued order.
    jobs: Vec<(Option<&'static str>, J)>,
}

impl<J> Default for Settle<J> {
    fn default() -> Self {
        Self {
            busy: false,
            armed: false,
            since: None,
            jobs: Vec::new(),
        }
    }
}

impl<J> Settle<J> {
    /// Queues `job` (a `Some` key replaces its older job in place), or hands
    /// back everything to run now when the page is visible and idle. The
    /// caller runs the jobs after dropping its borrow: they may re-enter.
    pub(super) fn submit(&mut self, key: Option<&'static str>, job: J, visible: bool) -> Vec<J> {
        let queued = key.and_then(|key| self.jobs.iter_mut().find(|(k, _)| *k == Some(key)));
        match queued {
            Some((_, old)) => *old = job,
            None => self.jobs.push((key, job)),
        }
        if !self.busy && visible {
            self.drain()
        } else {
            Vec::new()
        }
    }

    /// `showing` / `hiding`.
    pub(super) fn started(&mut self, now: Instant) {
        self.busy = true;
        self.since = Some(now);
    }

    pub(super) fn shown(&mut self) -> Vec<J> {
        self.busy = false;
        self.drain()
    }

    /// The page slid away (or a swipe back was cancelled): its jobs wait for
    /// the next `shown`.
    pub(super) fn hidden(&mut self) {
        self.busy = false;
    }

    /// True when the caller should start a safety-net timer.
    pub(super) fn arm(&mut self) -> bool {
        if self.jobs.is_empty() || self.armed {
            return false;
        }
        self.armed = true;
        true
    }

    pub(super) fn deadline(&mut self, visible: bool, now: Instant) -> Deadline<J> {
        if self.busy {
            let rest = self
                .since
                .map(|since| SAFETY_NET.saturating_sub(now.saturating_duration_since(since)))
                .filter(|rest| !rest.is_zero());
            if let Some(rest) = rest {
                return Deadline::Rearm(rest);
            }
        }
        self.armed = false;
        if visible {
            self.busy = false;
            Deadline::Run(self.drain())
        } else {
            Deadline::Run(Vec::new())
        }
    }

    fn drain(&mut self) -> Vec<J> {
        self.jobs.drain(..).map(|(_, job)| job).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Option<&str> = Some("rows");

    fn busy(now: Instant) -> Settle<u32> {
        let mut settle = Settle::default();
        settle.started(now);
        settle
    }

    #[test]
    fn runs_at_once_when_visible_and_idle() {
        let mut settle = Settle::default();
        assert_eq!(settle.submit(KEY, 1, true), vec![1]);
        assert_eq!(settle.shown(), Vec::<u32>::new());
    }

    #[test]
    fn queued_while_busy_then_shown_in_order() {
        let mut settle = busy(Instant::now());
        assert!(settle.submit(Some("a"), 1, true).is_empty());
        assert!(settle.submit(Some("b"), 2, true).is_empty());
        assert_eq!(settle.shown(), vec![1, 2]);
    }

    #[test]
    fn same_key_keeps_first_position_and_newest_value() {
        let mut settle = busy(Instant::now());
        settle.submit(Some("a"), 1, true);
        settle.submit(Some("b"), 2, true);
        settle.submit(Some("a"), 3, true);
        assert_eq!(settle.shown(), vec![3, 2]);
    }

    #[test]
    fn none_keys_never_coalesce() {
        let mut settle = busy(Instant::now());
        settle.submit(None, 1, true);
        settle.submit(None, 2, true);
        assert_eq!(settle.shown(), vec![1, 2]);
    }

    #[test]
    fn hidden_page_queues_even_when_idle() {
        let mut settle = Settle::default();
        assert!(settle.submit(KEY, 1, false).is_empty());
        assert_eq!(settle.shown(), vec![1]);
    }

    #[test]
    fn hidden_keeps_the_queue_for_the_next_shown() {
        let mut settle = busy(Instant::now());
        settle.submit(KEY, 1, true);
        settle.hidden();
        assert_eq!(settle.shown(), vec![1]);
    }

    #[test]
    fn deadline_drains_only_when_visible() {
        let start = Instant::now();
        let late = start + SAFETY_NET;
        let mut settle = busy(start);
        settle.submit(KEY, 1, true);
        assert_eq!(settle.deadline(false, late), Deadline::Run(vec![]));
        assert_eq!(settle.deadline(true, late), Deadline::Run(vec![1]));
        // busy was cleared: the next submit runs at once.
        assert_eq!(settle.submit(KEY, 2, true), vec![2]);
    }

    #[test]
    fn deadline_during_a_fresh_slide_rearms() {
        let start = Instant::now();
        let mut settle = busy(start);
        settle.submit(KEY, 1, true);
        assert!(settle.arm());
        // A newer slide starts 0.8 s in; the first timer fires at 1 s.
        settle.started(start + Duration::from_millis(800));
        assert_eq!(
            settle.deadline(true, start + SAFETY_NET),
            Deadline::Rearm(Duration::from_millis(800))
        );
        assert!(!settle.arm(), "still armed while re-armed");
        assert_eq!(
            settle.deadline(true, start + Duration::from_millis(1800)),
            Deadline::Run(vec![1])
        );
    }

    #[test]
    fn arm_once_until_deadline_and_never_without_jobs() {
        let start = Instant::now();
        let mut settle = busy(start);
        assert!(!settle.arm());
        settle.submit(KEY, 1, true);
        assert!(settle.arm());
        assert!(!settle.arm());
        settle.deadline(false, start + SAFETY_NET);
        assert!(settle.arm());
    }

    #[test]
    fn started_after_shown_queues_again() {
        let mut settle = Settle::default();
        settle.shown();
        settle.started(Instant::now());
        assert!(settle.submit(KEY, 1, true).is_empty());
    }
}
