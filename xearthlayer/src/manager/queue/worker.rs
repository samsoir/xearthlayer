//! The downloader and installer threads.

use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::Arc;

use xearthlayer_package::PackageMetadata;

use super::job::{JobEvent, JobId, JobOutcome};
use super::ledger::{Admission, Filesystem};
use super::stages::{InstallContext, Stages};
use super::state::{outcome_of, Phase, Ready, Shared, State, Take};
use crate::manager::cancel::CancelToken;
use crate::manager::download::DownloadProgressCallback;
use crate::manager::error::{ManagerError, ManagerResult};
use crate::manager::installer::InstallStage;
use crate::panic::panic_message;

/// Run one `Stages` call. A panic becomes `ManagerError::Panicked`, so it
/// fails that job and the thread goes on to the next one; whatever payload
/// the call was given was dropped as it unwound.
pub(super) fn guarded<T>(
    stage: &'static str,
    call: impl FnOnce() -> ManagerResult<T>,
) -> ManagerResult<T> {
    panic::catch_unwind(AssertUnwindSafe(call)).unwrap_or_else(|payload| {
        Err(ManagerError::Panicked {
            stage,
            message: panic_message(payload.as_ref()),
        })
    })
}

pub(super) fn run_downloader<S: Stages>(shared: Arc<Shared<S>>) {
    sweep(&shared);
    while let Some((id, metadata, token)) = next_download(&shared) {
        download_one(&shared, id, &metadata, &token);
    }
}

/// Sweep before the first job, then let both threads take jobs. A panic
/// in the sweep is logged and counts as swept: what it left is swept on the
/// next start, and the queue must not wait for it forever.
pub(super) fn sweep<S: Stages>(shared: &Shared<S>) {
    if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| shared.stages.sweep())) {
        tracing::error!(
            "install queue sweep panicked: {}",
            panic_message(payload.as_ref())
        );
    }
    let mut state = shared.lock();
    state.swept = true;
    shared.changed.notify_all();
}

fn next_download<S: Stages>(shared: &Shared<S>) -> Option<(JobId, PackageMetadata, CancelToken)> {
    let mut state = shared.lock();
    loop {
        match state.take_download() {
            Take::Job(next) => {
                shared.emit(next.0, JobEvent::Preparing);
                return Some(next);
            }
            Take::Exit => return None,
            Take::Wait => state = shared.wait(state),
        }
    }
}

/// What a download that returned its package leads to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AfterDownload {
    /// The queue is shutting down: the installer may already have drained
    /// its queue and left, so the job ends here.
    Cancel,
    /// Cancelled while its last part arrived (#500): the job ends here once
    /// its temp tree is deleted, not in the install queue where it would
    /// wait for every install ahead of it.
    CancelAfterDrop,
    /// Queue it for the installer.
    Queue,
    /// The job is gone (an abandon finished it): only drop the package.
    Discard,
}

/// The step after `id`'s download returned its package; `cancelled` is its
/// token. Shutdown wins, then the cancel.
pub(super) fn after_download<D>(state: &State<D>, id: JobId, cancelled: bool) -> AfterDownload {
    if state.shutting_down {
        AfterDownload::Cancel
    } else if cancelled {
        AfterDownload::CancelAfterDrop
    } else if state.jobs.contains_key(&id) {
        AfterDownload::Queue
    } else {
        AfterDownload::Discard
    }
}

pub(super) fn download_one<S: Stages>(
    shared: &Arc<Shared<S>>,
    id: JobId,
    metadata: &PackageMetadata,
    token: &CancelToken,
) {
    let sized = guarded("prepare", || {
        let prepared = shared.stages.prepare(metadata)?;
        let size = shared.stages.download_size(&prepared);
        Ok((prepared, size))
    });
    let (prepared, size) = match sized {
        Ok(sized) => sized,
        Err(e) => return shared.finish_now(id, outcome_of(e)),
    };
    if let Err(outcome) = admit(shared, id, size, token) {
        // Its temp directory goes before the job finishes, so a waiter
        // that returns finds it gone.
        drop(prepared);
        return shared.finish_now(id, outcome);
    }
    let progress = progress_callback(shared, id);
    match guarded("download", || {
        shared.stages.download(prepared, token, progress)
    }) {
        Ok(downloaded) => {
            let mut state = shared.lock();
            match after_download(&state, id, token.is_cancelled()) {
                AfterDownload::Cancel => shared.finish(&mut state, id, JobOutcome::Cancelled),
                AfterDownload::CancelAfterDrop => {
                    // Its temp tree goes first, so a waiter that returns
                    // finds it gone; an abandon may have finished the job
                    // meanwhile.
                    drop(state);
                    drop(downloaded);
                    let mut state = shared.lock();
                    if state.jobs.contains_key(&id) {
                        shared.finish(&mut state, id, JobOutcome::Cancelled);
                    }
                    return;
                }
                AfterDownload::Queue => {
                    if let Some(entry) = state.jobs.get_mut(&id) {
                        entry.phase = Phase::Downloaded;
                    }
                    shared.emit(id, JobEvent::Downloaded);
                    state.installs.push_back((id, Ready::Install(downloaded)));
                    shared.changed.notify_all();
                    return;
                }
                AfterDownload::Discard => {}
            }
            drop(state);
            drop(downloaded); // its temp directory goes outside the lock
        }
        Err(e) => shared.finish_now(id, outcome_of(e)),
    }
}

/// Wait until the ledger admits `size` bytes. Otherwise returns how the
/// job ends: it can never fit, the capacity could not be read, or it was
/// cancelled. The caller finishes it, once the prepared package is dropped.
fn admit<S: Stages>(
    shared: &Shared<S>,
    id: JobId,
    size: u64,
    token: &CancelToken,
) -> Result<(), JobOutcome> {
    let mut state = shared.lock();
    if !state.capacity_known {
        // statvfs can block on a slow or network filesystem, so it is read
        // unlocked, then used only if no reading was taken meanwhile.
        drop(state);
        let capacity = guarded("capacity", || shared.stages.capacity());
        state = shared.lock();
        state.take_capacity(capacity)?;
    }
    loop {
        let (temp, packages) = (shared.stages.temp_dir(), shared.stages.packages_root());
        match admit_step(&mut state, id, size, token.is_cancelled(), temp, packages) {
            AdmitStep::Admitted => return Ok(()),
            AdmitStep::End(outcome) => return Err(outcome),
            AdmitStep::Wait {
                needed,
                available,
                first,
            } => {
                if first {
                    shared.emit(id, JobEvent::WaitingForSpace { needed, available });
                }
                state = shared.wait(state);
            }
        }
    }
}

/// One look at the ledger for a package of `size` bytes.
#[derive(Debug)]
pub(super) enum AdmitStep {
    /// Reserved: the job is `Downloading`.
    Admitted,
    /// Wait for an install to free space. `first` when the job just began
    /// waiting, so the caller reports it once.
    Wait {
        needed: u64,
        available: u64,
        first: bool,
    },
    /// The job ends: cancelled (its token, or shutdown), or it can never
    /// fit, failing with the folder whose filesystem refused it.
    End(JobOutcome),
}

/// Ask the ledger to admit `id`'s `size` bytes; `cancelled` is its token,
/// `temp` and `packages` the folders a refusal names.
pub(super) fn admit_step<D>(
    state: &mut State<D>,
    id: JobId,
    size: u64,
    cancelled: bool,
    temp: &Path,
    packages: &Path,
) -> AdmitStep {
    if cancelled || state.shutting_down {
        return AdmitStep::End(JobOutcome::Cancelled);
    }
    match state.ledger.admit(id, size) {
        Admission::Admitted => {
            if let Some(entry) = state.jobs.get_mut(&id) {
                entry.phase = Phase::Downloading;
            }
            AdmitStep::Admitted
        }
        Admission::Never {
            filesystem,
            required,
            available,
        } => {
            let path = match filesystem {
                Filesystem::Temp => temp,
                Filesystem::Packages => packages,
            };
            AdmitStep::End(JobOutcome::Failed(ManagerError::InsufficientDiskSpace {
                path: path.to_path_buf(),
                required_bytes: required,
                available_bytes: available,
            }))
        }
        Admission::Wait { needed, available } => {
            let entry = state
                .jobs
                .get_mut(&id)
                .expect("an admitting job has an entry");
            let first = entry.phase != Phase::WaitingForSpace;
            entry.phase = Phase::WaitingForSpace;
            AdmitStep::Wait {
                needed,
                available,
                first,
            }
        }
    }
}

fn progress_callback<S: Stages>(shared: &Arc<Shared<S>>, id: JobId) -> DownloadProgressCallback {
    let shared = Arc::clone(shared);
    Box::new(move |progress| {
        let state = shared.lock();
        if state
            .jobs
            .get(&id)
            .is_some_and(|e| e.phase == Phase::Downloading)
        {
            shared.emit(id, JobEvent::Downloading(progress));
        }
    })
}

pub(super) fn run_installer<S: Stages>(shared: Arc<Shared<S>>) {
    while let Some((id, ready, token)) = next_install(&shared) {
        match ready {
            Ready::Install(downloaded) => install_one(&shared, id, downloaded, token),
            Ready::Remove => remove_one(&shared, id, token),
        }
    }
}

/// Take the next ready job and mark it as the installer's, all under one
/// lock: `cancel` only removes queued work it finds in `installs`. Removes
/// skip the downloader, so the installer too waits for the sweep.
fn next_install<S: Stages>(
    shared: &Shared<S>,
) -> Option<(JobId, Ready<S::Downloaded>, CancelToken)> {
    let mut state = shared.lock();
    loop {
        match state.take_install() {
            Take::Job(next) => return Some(next),
            Take::Exit => return None,
            Take::Wait => state = shared.wait(state),
        }
    }
}

pub(super) fn install_one<S: Stages>(
    shared: &Shared<S>,
    id: JobId,
    downloaded: S::Downloaded,
    token: CancelToken,
) {
    if token.is_cancelled() {
        drop(downloaded); // its temp directory goes outside the lock, first
        return shared.finish_now(id, JobOutcome::Cancelled);
    }
    let context = Context { shared, id, token };
    let result = guarded("install", || shared.stages.install(downloaded, &context));
    let mut state = shared.lock();
    state.swapping = false; // an install that never ended its swap, or panicked mid-swap
    let outcome = match result {
        Ok(installed) => JobOutcome::Installed(installed),
        Err(e) => outcome_of(e),
    };
    shared.finish(&mut state, id, outcome);
}

pub(super) fn remove_one<S: Stages>(shared: &Shared<S>, id: JobId, token: CancelToken) {
    let (region, package_type) = {
        let mut state = shared.lock();
        if token.is_cancelled() {
            shared.finish(&mut state, id, JobOutcome::Cancelled);
            return;
        }
        shared.emit(id, JobEvent::Removing);
        let summary = &state.jobs[&id].summary;
        (summary.region.clone(), summary.package_type)
    };
    let result = guarded("remove", || shared.stages.remove(&region, package_type));
    let outcome = match result {
        Ok(()) => JobOutcome::Removed,
        Err(e) => outcome_of(e),
    };
    shared.finish_now(id, outcome);
}

/// What an install sees of its queue.
struct Context<'a, S: Stages> {
    shared: &'a Shared<S>,
    id: JobId,
    token: CancelToken,
}

impl<S: Stages> InstallContext for Context<'_, S> {
    fn stage(&self, stage: InstallStage) {
        let _state = self.shared.lock();
        self.shared.emit(self.id, JobEvent::Installing(stage));
    }

    fn cancel_token(&self) -> &CancelToken {
        &self.token
    }

    fn begin_swap(&self) -> bool {
        let mut state = self.shared.lock();
        state.begin_swap(self.id, self.token.is_cancelled())
    }

    /// The job stays `Swapping`, so a cancel still answers `TooLate`.
    fn end_swap(&self) {
        let mut state = self.shared.lock();
        state.swapping = false;
        self.shared.changed.notify_all();
    }
}
