//! The queue's shared state, and the transitions every thread uses.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use xearthlayer_package::{package_mountpoint, PackageMetadata};

use super::job::{
    CancelResult, Job, JobEvent, JobId, JobKind, JobOutcome, JobSummary, QueueObserver,
};
use super::ledger::{Capacity, DiskLedger};
use super::lock::QueueLock;
use super::stages::Stages;
use crate::manager::cancel::CancelToken;
use crate::manager::error::{ManagerError, ManagerResult};
use crate::panic::panic_message;

/// Where a job is. The phase decides what cancelling it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Queued,
    Preparing,
    WaitingForSpace,
    Downloading,
    Downloaded,
    Installing,
    Swapping,
    Removing,
    /// Cancelled while downloaded: the cancelling caller is deleting its
    /// temp tree and finishes the job once that is done.
    Cancelling,
}

pub(super) struct Entry {
    pub(super) job: Job,
    pub(super) summary: JobSummary,
    pub(super) token: CancelToken,
    pub(super) phase: Phase,
}

/// Work waiting for the installer.
pub(super) enum Ready<D> {
    Install(D),
    Remove,
}

/// A downloaded package `cancel` took out of the install queue. The
/// caller drops it once unlocked, which deletes its temp tree, and then
/// finishes the job if `finish_after` is set.
pub(super) struct Taken<D> {
    pub(super) id: JobId,
    /// Held only to be dropped.
    _payload: D,
    pub(super) finish_after: bool,
}

/// What a thread's next look at the queue gives it.
pub(super) enum Take<T> {
    /// A job, now the thread's.
    Job(T),
    /// Nothing yet: wait for a change.
    Wait,
    /// The queue is shutting down and nothing is left: the thread ends.
    Exit,
}

/// What shutting the queue down left for the dropping caller.
#[derive(Debug)]
pub(super) struct ShutDown {
    /// Installs no thread took: the caller finishes them `Cancelled`.
    pub(super) queued: Vec<JobId>,
    /// Do not join the threads: the queue is abandoned, or still sweeping
    /// (a sweep cannot be cut short). They finish on their own.
    pub(super) detach: bool,
}

pub(super) struct State<D> {
    /// Every unfinished job.
    pub(super) jobs: BTreeMap<JobId, Entry>,
    /// Installs waiting for the downloader, in submission order.
    pub(super) downloads: VecDeque<JobId>,
    /// Work waiting for the installer, in the order it became ready.
    pub(super) installs: VecDeque<(JobId, Ready<D>)>,
    pub(super) ledger: DiskLedger,
    /// Whether the ledger's capacity was read in this busy period.
    pub(super) capacity_known: bool,
    pub(super) finished: BTreeMap<JobId, JobOutcome>,
    pub(super) swapping: bool,
    /// The startup sweep is done. Neither thread takes a job before.
    pub(super) swept: bool,
    pub(super) shutting_down: bool,
    /// Waiters stop waiting once no swap runs, and dropping the queue
    /// no longer joins its threads.
    pub(super) abandoned: bool,
}

impl<D> State<D> {
    pub(super) fn new() -> Self {
        Self {
            jobs: BTreeMap::new(),
            downloads: VecDeque::new(),
            installs: VecDeque::new(),
            ledger: DiskLedger::new(Capacity::Shared { free: 0 }),
            capacity_known: false,
            finished: BTreeMap::new(),
            swapping: false,
            swept: false,
            shutting_down: false,
            abandoned: false,
        }
    }

    /// Whether a job for `summary`'s package is already unfinished. Jobs
    /// are compared by package folder, as the store keys packages, so a
    /// region code in another case is the same package.
    pub(super) fn holds(&self, summary: &JobSummary) -> bool {
        let folder = |s: &JobSummary| package_mountpoint(&s.region, s.package_type);
        let wanted = folder(summary);
        self.jobs.values().any(|e| folder(&e.summary) == wanted)
    }

    /// Accept `job`: refused once the queue is shutting down or abandoned,
    /// or if its package already has an unfinished job. An install waits
    /// for the downloader; a remove goes straight to the installer.
    pub(super) fn submit(&mut self, job: Job) -> ManagerResult<JobId> {
        let summary = job.summary();
        if self.shutting_down || self.abandoned {
            return Err(ManagerError::QueueClosed);
        }
        if self.holds(&summary) {
            return Err(ManagerError::AlreadyQueued {
                region: summary.region,
                package_type: summary.package_type.to_string(),
            });
        }
        let id = JobId::next();
        let kind = summary.kind;
        self.jobs.insert(
            id,
            Entry {
                job,
                summary,
                token: CancelToken::new(),
                phase: Phase::Queued,
            },
        );
        match kind {
            JobKind::Install => self.downloads.push_back(id),
            JobKind::Remove => self.installs.push_back((id, Ready::Remove)),
        }
        Ok(id)
    }

    /// The downloader's next job, marked `Preparing`, in submission order.
    /// Nothing once shutting down. The caller reports `Preparing`.
    pub(super) fn take_download(&mut self) -> Take<(JobId, PackageMetadata, CancelToken)> {
        if self.shutting_down {
            return Take::Exit;
        }
        let Some(id) = self.downloads.pop_front() else {
            return Take::Wait;
        };
        let entry = self
            .jobs
            .get_mut(&id)
            .expect("a queued download has an entry");
        entry.phase = Phase::Preparing;
        let Job::Install(metadata) = &entry.job else {
            unreachable!("only installs are queued for download")
        };
        Take::Job((id, metadata.clone(), entry.token.clone()))
    }

    /// The installer's next job, in the order it became ready, marked as
    /// the installer's. Removes skip the downloader, so nothing is taken,
    /// not even an exit, before the sweep. Ready work is still taken while
    /// shutting down.
    pub(super) fn take_install(&mut self) -> Take<(JobId, Ready<D>, CancelToken)> {
        if !self.swept {
            return Take::Wait;
        }
        if let Some((id, ready)) = self.installs.pop_front() {
            let entry = self.jobs.get_mut(&id).expect("a ready job has an entry");
            entry.phase = match ready {
                Ready::Install(_) => Phase::Installing,
                Ready::Remove => Phase::Removing,
            };
            return Take::Job((id, ready, entry.token.clone()));
        }
        if self.shutting_down {
            Take::Exit
        } else {
            Take::Wait
        }
    }

    /// Apply a capacity `reading` if none was taken in this busy period;
    /// a reading taken while another landed is discarded. A failed reading
    /// fails the job asking.
    pub(super) fn take_capacity(
        &mut self,
        reading: ManagerResult<Capacity>,
    ) -> Result<(), JobOutcome> {
        if self.capacity_known {
            return Ok(());
        }
        match reading {
            Ok(capacity) => {
                self.ledger.set_capacity(capacity);
                self.capacity_known = true;
                Ok(())
            }
            Err(e) => Err(JobOutcome::Failed(e)),
        }
    }

    /// Claim the swap for `id`: refused if its job was `cancelled` first.
    pub(super) fn begin_swap(&mut self, id: JobId, cancelled: bool) -> bool {
        if cancelled {
            return false;
        }
        if let Some(entry) = self.jobs.get_mut(&id) {
            entry.phase = Phase::Swapping;
        }
        self.swapping = true;
        true
    }

    /// Stop the queue: refuse new work, cancel every job and take the
    /// installs no thread took out of the download queue.
    pub(super) fn shut_down(&mut self) -> ShutDown {
        self.shutting_down = true;
        for entry in self.jobs.values() {
            entry.token.cancel();
        }
        ShutDown {
            queued: self.downloads.drain(..).collect(),
            detach: self.abandoned || !self.swept,
        }
    }

    /// Whether a waiter for `ids` waits on: one of them is unfinished,
    /// unless the queue was abandoned and no swap is running.
    pub(super) fn still_waiting_for(&self, ids: &[JobId]) -> bool {
        ids.iter().any(|id| self.jobs.contains_key(id)) && !self.released_waiters()
    }

    /// Whether a waiter for the queue to go idle waits on.
    pub(super) fn still_busy(&self) -> bool {
        !self.jobs.is_empty() && !self.released_waiters()
    }

    /// Once abandoned, waiters wait only for a running swap.
    fn released_waiters(&self) -> bool {
        self.abandoned && !self.swapping
    }

    /// Claim every outcome not yet claimed.
    pub(super) fn take_finished(&mut self) -> BTreeMap<JobId, JobOutcome> {
        std::mem::take(&mut self.finished)
    }
}

pub(super) struct Shared<S: Stages> {
    pub(super) stages: S,
    observer: Arc<dyn QueueObserver>,
    state: Mutex<State<S::Downloaded>>,
    pub(super) changed: Condvar,
    /// Held until the last holder of this state goes: normally after both
    /// threads are joined, and when the queue is abandoned, after the
    /// detached threads finish, so no new queue sweeps under them.
    _lock: QueueLock,
}

impl<S: Stages> Shared<S> {
    pub(super) fn new(stages: S, observer: Arc<dyn QueueObserver>, lock: QueueLock) -> Self {
        Self {
            stages,
            observer,
            state: Mutex::new(State::new()),
            changed: Condvar::new(),
            _lock: lock,
        }
    }

    /// The state lock. A panicking thread must not wedge the others, so a
    /// poisoned lock is taken over.
    pub(super) fn lock(&self) -> MutexGuard<'_, State<S::Downloaded>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn wait<'a>(
        &self,
        guard: MutexGuard<'a, State<S::Downloaded>>,
    ) -> MutexGuard<'a, State<S::Downloaded>> {
        self.changed.wait(guard).unwrap_or_else(|p| p.into_inner())
    }

    /// Report an event. Callers hold the lock, so one job's events can
    /// never be reordered between threads.
    /// An observer that panics is logged and otherwise ignored: unwinding
    /// here would leave the job unfinished with the lock poisoned.
    pub(super) fn emit(&self, id: JobId, event: JobEvent<'_>) {
        let call = panic::catch_unwind(AssertUnwindSafe(|| self.observer.on_event(id, &event)));
        if let Err(payload) = call {
            tracing::error!(
                job = id.0,
                "install queue observer panicked: {}",
                panic_message(payload.as_ref())
            );
        }
    }

    /// Cancel `id`. A job no thread holds (queued, or downloaded and
    /// waiting for the installer) is taken out of its queue and finished
    /// here; one a thread holds only has its token raised, and that thread
    /// finishes it. Only the thread that took a job finishes it. A
    /// downloaded job is finished only after its temp tree is deleted, so
    /// a waiter that returns can rely on it being gone.
    pub(super) fn cancel(&self, id: JobId) -> CancelResult {
        let mut state = self.lock();
        let (result, taken) = self.cancel_locked(&mut state, id, true);
        drop(state);
        self.clean_up(taken.into_iter().collect());
        result
    }

    /// Cancel every unfinished job in one critical section, so no job can
    /// reach its swap while the others are being cancelled. With `abandon`,
    /// also stop waiters from waiting for anything but a running swap, and
    /// finish downloaded jobs at once rather than after their cleanup.
    pub(super) fn cancel_every(&self, abandon: bool) {
        let mut state = self.lock();
        let taken = self.cancel_every_locked(&mut state, abandon);
        drop(state);
        if abandon {
            // Nothing waits for these deletes, so neither does the caller.
            drop_elsewhere(taken);
        } else {
            self.clean_up(taken);
        }
    }

    /// `cancel_every` under a held lock. Returns the downloaded packages it
    /// took out of the install queue, for the caller to drop once it has
    /// unlocked: deferred (`finish_after`) unless abandoning.
    pub(super) fn cancel_every_locked(
        &self,
        state: &mut State<S::Downloaded>,
        abandon: bool,
    ) -> Vec<Taken<S::Downloaded>> {
        let ids: Vec<JobId> = state.jobs.keys().copied().collect();
        let taken = ids
            .into_iter()
            .filter_map(|id| self.cancel_locked(state, id, !abandon).1)
            .collect();
        if abandon {
            state.abandoned = true;
            self.changed.notify_all();
        }
        taken
    }

    /// Drop what `cancel_locked` took, outside the lock, then finish the
    /// jobs it left `Cancelling`.
    fn clean_up(&self, taken: Vec<Taken<S::Downloaded>>) {
        let deferred: Vec<JobId> = taken
            .iter()
            .filter(|t| t.finish_after)
            .map(|t| t.id)
            .collect();
        drop(taken); // temp directories go outside the lock
        if deferred.is_empty() {
            return;
        }
        let mut state = self.lock();
        for id in deferred {
            self.finish(&mut state, id, JobOutcome::Cancelled);
        }
    }

    /// `cancel` under a held lock. Returns a downloaded package it took out
    /// of the install queue, for the caller to drop once it has unlocked.
    /// With `defer`, that job is left `Cancelling` for the caller to finish
    /// after the drop; without it, the job is finished here.
    fn cancel_locked(
        &self,
        state: &mut State<S::Downloaded>,
        id: JobId,
        defer: bool,
    ) -> (CancelResult, Option<Taken<S::Downloaded>>) {
        let Some(entry) = state.jobs.get(&id) else {
            return (CancelResult::Unknown, None);
        };
        match entry.phase {
            Phase::Swapping | Phase::Removing => (CancelResult::TooLate, None),
            // Already cancelled; its canceller finishes it.
            Phase::Cancelling => (CancelResult::Cancelled, None),
            Phase::Queued | Phase::Downloaded => {
                // No thread holds it: take it out of its queue here.
                state.downloads.retain(|&queued| queued != id);
                let ready = state
                    .installs
                    .iter()
                    .position(|(queued, _)| *queued == id)
                    .and_then(|at| state.installs.remove(at));
                let taken = match ready {
                    Some((_, Ready::Install(payload))) => Some(Taken {
                        id,
                        _payload: payload,
                        finish_after: defer,
                    }),
                    Some((_, Ready::Remove)) | None => None,
                };
                if taken.as_ref().is_some_and(|t| t.finish_after) {
                    if let Some(entry) = state.jobs.get_mut(&id) {
                        entry.phase = Phase::Cancelling;
                    }
                } else {
                    self.finish(state, id, JobOutcome::Cancelled);
                }
                (CancelResult::Cancelled, taken)
            }
            Phase::Preparing | Phase::WaitingForSpace | Phase::Downloading | Phase::Installing => {
                entry.token.cancel();
                self.changed.notify_all(); // wakes a downloader waiting for space
                (CancelResult::Cancelled, None)
            }
        }
    }

    /// Record `id`'s outcome and wake every waiter. Callers hold the lock.
    pub(super) fn finish(&self, state: &mut State<S::Downloaded>, id: JobId, outcome: JobOutcome) {
        let removed = state.jobs.remove(&id);
        debug_assert!(removed.is_some(), "job {} finished twice", id.0);
        match &outcome {
            JobOutcome::Installed(_) => state.ledger.installed(id),
            _ => state.ledger.release(id),
        }
        self.emit(id, JobEvent::Finished(&outcome));
        state.finished.insert(id, outcome);
        if state.jobs.is_empty() {
            state.capacity_known = false;
        }
        self.changed.notify_all();
    }

    pub(super) fn finish_now(&self, id: JobId, outcome: JobOutcome) {
        let mut state = self.lock();
        self.finish(&mut state, id, outcome);
    }
}

/// Drop `taken` on a thread of its own, or here if none can be made.
/// Abandoned jobs are already finished, so nothing is left to do after.
fn drop_elsewhere<D: Send + 'static>(taken: Vec<Taken<D>>) {
    if taken.is_empty() {
        return;
    }
    debug_assert!(taken.iter().all(|t| !t.finish_after));
    // A spawn that fails drops the closure, and with it `taken`, here.
    let _ = std::thread::Builder::new()
        .name("xel-queue-discard".into())
        .spawn(move || drop(taken));
}

/// A stage's error as a job outcome.
pub(super) fn outcome_of(error: ManagerError) -> JobOutcome {
    match error {
        ManagerError::Cancelled => JobOutcome::Cancelled,
        e => JobOutcome::Failed(e),
    }
}
