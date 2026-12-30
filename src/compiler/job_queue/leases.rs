//! A contender is a pending command, never a suspended worker. It has no
//! reservation, token, or lease. The ordinary dispatch loop wakes it on a
//! timer and repeats peer reuse before considering another lease probe.
//! A wake transfers the command back to the ready queue. No resume message
//! can outlive the attempt. On cancellation, discard only pending commands.
//! Active workers keep their original tokens until completion. A rejected
//! request can release its lease early, while deferred publications retain
//! their leases until their producers finish or the attempt is abandoned.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use cargo_util::collections::HashMap;

use super::{BuildRunner, JobId, Pending, UnitIndex, WaitRole, lease};
use crate::compiler::locking::AdmissionProbe;
use crate::shared_storage::locking::StorageLock;

const MAX_WAIT: Duration = Duration::from_secs(10);
const MAX_DELAY: Duration = Duration::from_millis(80);

pub(super) struct Wait {
    hint: Option<lease::Hint>,
    pub(super) start: Instant,
    delay: Duration,
}

impl Wait {
    fn expired(&self, now: Instant) -> bool {
        now >= self.start + MAX_WAIT
    }

    fn next(&mut self, now: Instant) -> Instant {
        let next = (now + self.delay).min(self.start + MAX_WAIT);
        self.delay = (2 * self.delay).min(MAX_DELAY);
        next
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Wake {
    at: Instant,
    index: UnitIndex,
    payload: Option<PayloadWait>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PayloadWait {
    started: Instant,
    until: Instant,
}

impl Wake {
    fn reader(now: Instant, index: UnitIndex, payload_until: Option<Instant>) -> Self {
        let tick = now + Duration::from_millis(5);
        Self {
            at: payload_until.map_or(tick, |end| end.min(tick)),
            index,
            payload: payload_until.map(|until| PayloadWait {
                started: now,
                until,
            }),
        }
    }

    /// A newly vacant slot takes precedence over the polling interval.
    /// Recheck demand after each release, before waking another script.
    fn script<T>(
        waiting: &mut BTreeMap<Self, T>,
        now: Instant,
        busy: bool,
        receiving: impl Fn(UnitIndex) -> bool,
    ) -> Option<T> {
        if busy {
            return Self::due(waiting, now, receiving);
        }
        let (wake, job) = waiting.pop_first()?;
        tracing::trace!(index = ?wake.index, "resuming native script to fill a worker slot");
        Some(job)
    }

    /// Poll only queued jobs. Keep the original deadline across polls
    /// and leave other ready jobs eligible during the same turn.
    fn due<T>(
        waiting: &mut BTreeMap<Self, T>,
        now: Instant,
        receiving: impl Fn(UnitIndex) -> bool,
    ) -> Option<T> {
        while waiting.first_key_value()?.0.at <= now {
            let (mut wake, job) = waiting.pop_first()?;
            if let Some(PayloadWait { started, until }) = wake.payload {
                let expired = now >= until;
                if !expired && receiving(wake.index) {
                    wake.at = (now + Duration::from_millis(5)).min(until);
                    assert!(waiting.insert(wake, job).is_none());
                    continue;
                }
                tracing::trace!(index = ?wake.index, elapsed = ?now.duration_since(started),
                    expired, "finished yielding to a storage transfer");
            }
            return Some(job);
        }
        None
    }
}

#[derive(Default)]
pub(super) struct Leases {
    waiting: BTreeMap<Wake, Pending>,
    // Polling a transfer needs no descriptor. Keep these separate from
    // lock retries so they don't truncate a running library's own wait.
    scripts: BTreeMap<Wake, Pending>,
    // Use at most one backoff interval across the whole attempt. A long
    // dependency chain must not accumulate a fresh delay at every link.
    payload_until: Option<Instant>,
    pub(super) owners: HashMap<JobId, StorageLock>,
    pub(super) deferred: usize,
}

impl Leases {
    pub(super) fn descriptors(&self) -> usize {
        self.owners.len() + self.deferred
    }

    pub(super) fn probe(
        &self,
        runner: &BuildRunner<'_, '_>,
        job: &Pending,
        index: UnitIndex,
        workers: usize,
    ) -> lease::Probe {
        // Local output conflicts were checked first. Unrelated active
        // commands can finish without this job. Don't wait with a guard
        // on this physical key or delay its representative or recovery.
        // Reserve the extra descriptor so a new owner can still run.
        if runner.unit_cache.is_none()
            || job.wait_role != WaitRole::Independent
            || runner.locks.holds_guard(index)
            || runner.locks.must_rebuild(index)
            || workers >= runner.locks.worker_limit(self.descriptors() + 1)
        {
            return lease::Probe::Proceed;
        }
        if job
            .lease_wait
            .as_ref()
            .is_some_and(|wait| wait.expired(Instant::now()))
        {
            tracing::debug!(?index, "build cache lease wait expired");
            return lease::Probe::Proceed;
        }
        let hint = job.lease_wait.as_ref().and_then(|wait| wait.hint);
        let probe = lease::probe(runner, &job.unit, hint);
        if !matches!(probe, lease::Probe::Busy(_))
            && let Some(wait) = &job.lease_wait
        {
            tracing::debug!(?index, elapsed = ?wait.start.elapsed(), "finished waiting for build cache lease");
        }
        probe
    }

    pub(super) fn cancel_waits(&mut self) {
        let count = self.waiting.len() + self.scripts.len();
        if count != 0 {
            tracing::debug!(count, "cancelling build cache waits");
            self.waiting.clear();
            self.scripts.clear();
        }
    }

    pub(super) fn has_scripts(&self) -> bool {
        !self.scripts.is_empty()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.probe_deadline()
            .into_iter()
            .chain(self.scripts.first_key_value().map(|(key, _)| key.at))
            .min()
    }

    pub(super) fn probe_deadline(&self) -> Option<Instant> {
        self.waiting.first_key_value().map(|(key, _)| key.at)
    }

    pub(super) fn payload_window(&mut self, now: Instant, deadline: Instant) -> Option<Instant> {
        if deadline <= now {
            return None;
        }
        let end = deadline.min(*self.payload_until.get_or_insert(now + MAX_DELAY));
        (now < end).then_some(end)
    }

    /// Give another job one turn or let an incoming transfer finish. A retry
    /// can still contend for a lease with an independent deadline.
    pub(super) fn yield_to_reader(
        &mut self,
        mut job: Pending,
        index: UnitIndex,
        until: Option<Instant>,
    ) {
        tracing::trace!(?index, ?until, "yielding to an active storage lookup");
        let wake = Wake::reader(Instant::now(), index, until);
        job.probe = AdmissionProbe::Retry;
        let waiting = if until.is_some() && job.unit.mode.is_run_custom_build() {
            &mut self.scripts
        } else {
            &mut self.waiting
        };
        assert!(waiting.insert(wake, job).is_none());
    }

    pub(super) fn park(&mut self, mut job: Pending, index: UnitIndex, hint: lease::Hint) {
        let now = Instant::now();
        let wait = job.lease_wait.get_or_insert_with(|| {
            tracing::debug!(?index, "waiting for build cache lease");
            Wait {
                hint: None,
                start: now,
                delay: Duration::from_millis(5),
            }
        });
        wait.hint = Some(hint);
        let wake = Wake {
            at: wait.next(now),
            index,
            payload: None,
        };
        job.probe = AdmissionProbe::Retry;
        assert!(self.waiting.insert(wake, job).is_none());
    }

    pub(super) fn due(
        &mut self,
        now: Instant,
        idle: bool,
        busy: bool,
        receiving: impl Fn(UnitIndex) -> bool,
    ) -> Option<Pending> {
        Wake::due(&mut self.waiting, now, |index| idle && receiving(index))
            .or_else(|| Wake::script(&mut self.scripts, now, busy, receiving))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_share_the_unused_prefetch_window() {
        let mut leases = Leases::default();
        let now = Instant::now();
        assert_eq!(leases.payload_window(now, now), None);
        let deadline = now + Duration::from_secs(5);
        let end = now + MAX_DELAY;
        assert_eq!(leases.payload_window(now, deadline), Some(end));
        assert_eq!(
            leases.payload_window(now + MAX_DELAY / 2, deadline),
            Some(end)
        );
        assert_eq!(leases.payload_window(end, deadline), None);
        let shorter = now + Duration::from_millis(2);
        assert_eq!(
            Leases::default().payload_window(now, shorter),
            Some(shorter)
        );
        assert_eq!(Wake::reader(now, UnitIndex(1), Some(shorter)).at, shorter);
    }

    #[test]
    fn a_spare_slot_releases_one_script_before_the_next_poll() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(2);
        let first = Wake::reader(now, UnitIndex(1), Some(deadline));
        let second = Wake::reader(now, UnitIndex(2), Some(deadline));
        let mut waiting = BTreeMap::from([(first, "first"), (second, "second")]);
        assert!(Wake::script(&mut waiting, now, true, |_| panic!()).is_none());
        assert_eq!(
            Wake::script(&mut waiting, now, false, |_| panic!()),
            Some("first")
        );
        // The second script keeps the original deadline across polls.
        assert!(Wake::script(&mut waiting, second.at, true, |_| true).is_none());
        assert!(
            Wake::script(
                &mut waiting,
                now + Duration::from_millis(1500),
                true,
                |_| true
            )
            .is_none()
        );
        assert_eq!(
            Wake::script(&mut waiting, deadline, true, |_| panic!()),
            Some("second")
        );
        assert!(waiting.is_empty());
    }

    #[test]
    fn waiting_for_a_payload_preserves_other_deadlines() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let payload = Wake::reader(now, UnitIndex(1), Some(at(12)));
        let ordinary = Wake::reader(now, UnitIndex(2), None);
        let mut waiting = BTreeMap::from([(payload, "link"), (ordinary, "sibling")]);
        assert!(Wake::due(&mut waiting, at(4), |_| panic!()).is_none());
        assert_eq!(
            Wake::due(&mut waiting, at(5), |i| i == UnitIndex(1)),
            Some("sibling")
        );
        assert!(Wake::due(&mut waiting, at(10), |_| true).is_none());
        assert_eq!(waiting.first_key_value().unwrap().0.at, at(12));
        assert_eq!(Wake::due(&mut waiting, at(12), |_| panic!()), Some("link"));
        assert!(waiting.is_empty());
    }

    #[test]
    fn completed_or_cancelled_transfer_releases_the_waiter() {
        let now = Instant::now();
        let wake = Wake::reader(now, UnitIndex(7), Some(now + MAX_DELAY));
        let mut waiting = BTreeMap::from([(wake, 'a')]);
        assert!(Wake::due(&mut waiting, wake.at, |_| true).is_none());
        let next = waiting.first_key_value().unwrap().0.at;
        assert_eq!(Wake::due(&mut waiting, next, |_| false), Some('a'));
        assert!(waiting.is_empty());
    }

    #[test]
    fn retries_respect_original_deadline() {
        let start = Instant::now();
        let mut wait = Wait {
            hint: None,
            start,
            delay: Duration::from_millis(5),
        };
        let mut now = start;
        let mut polls = 0;
        while !wait.expired(now) {
            now = wait.next(now);
            polls += 1;
        }
        assert_eq!(now, start + MAX_WAIT);
        assert!(polls < 150);
    }
}
