//! Queue flow tests, driven by gated fake stages.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use xearthlayer_package::{PackageMetadata, PackageType};

use super::*;
use crate::manager::{
    CancelToken, DownloadProgressCallback, InstallResult, InstallStage, ManagerError, ManagerResult,
};

/// A latch a fake stage waits at, so the test decides when it proceeds.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }

    /// Wait until opened. False if `cancel` fires first.
    fn pass(&self, cancel: &CancelToken) -> bool {
        let mut open = self.open.lock().unwrap();
        while !*open {
            if cancel.is_cancelled() {
                return false;
            }
            open = self
                .cv
                .wait_timeout(open, Duration::from_millis(5))
                .unwrap()
                .0;
        }
        true
    }
}

/// Opens its gate when dropped, so a failing assertion unwinds instead of
/// leaving a queue thread blocked at the gate while the queue joins it.
struct OpenOnDrop(Arc<Gate>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

#[derive(Default)]
struct Fake {
    dir: Option<TempDir>,
    packages: PathBuf,
    free: AtomicU64,
    /// Free bytes on separate temp and packages filesystems, when set;
    /// otherwise both folders share `free`.
    split: Mutex<Option<(u64, u64)>>,
    sizes: Mutex<HashMap<String, u64>>,
    hold_download: Mutex<HashMap<String, Arc<Gate>>>,
    hold_install: Mutex<HashMap<String, Arc<Gate>>>,
    hold_swap: Mutex<HashMap<String, Arc<Gate>>>,
    /// Holds what follows the swap, like deleting the replaced version.
    hold_after_swap: Mutex<HashMap<String, Arc<Gate>>>,
    /// Holds a remove, like deleting a large package.
    hold_remove: Mutex<HashMap<String, Arc<Gate>>>,
    /// Holds dropping a downloaded package, like deleting its temp tree.
    hold_drop: Mutex<HashMap<String, Arc<Gate>>>,
    /// Installs that never call `end_swap`.
    skip_end_swap: Mutex<HashSet<String>>,
    fail_download: Mutex<HashSet<String>>,
    /// Downloads and installs that run on even once cancelled, like a
    /// download whose last byte arrives as the queue shuts down, or an
    /// install stuck in a long temp-directory delete.
    ignore_cancel: Mutex<HashSet<String>>,
    /// Downloads whose job is cancelled as their last part arrives: the
    /// download cancels its token, then completes.
    cancel_during_download: Mutex<HashSet<String>>,
    /// Title to the stage that panics for it.
    panic_in: Mutex<HashMap<String, &'static str>>,
    /// How many times the queue read the free space.
    free_reads: AtomicU64,
    /// Holds reading the free space, like statvfs on a slow filesystem.
    hold_free_read: Mutex<Option<Arc<Gate>>>,
    /// Holds the startup sweep, like deleting a large leftover package.
    hold_sweep: Mutex<Option<Arc<Gate>>>,
    panic_in_sweep: AtomicBool,
    log: Mutex<Vec<String>>,
}

impl Fake {
    fn record(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }
    fn maybe_panic(&self, title: &str, stage: &str) {
        let armed = self.panic_in.lock().unwrap().get(title) == Some(&stage);
        if armed {
            panic!("{stage} blew up for {title}");
        }
    }
    fn logged(&self, line: &str) -> bool {
        self.log.lock().unwrap().iter().any(|l| l == line)
    }
    fn gate(map: &Mutex<HashMap<String, Arc<Gate>>>, title: &str) -> Option<Arc<Gate>> {
        map.lock().unwrap().get(title).cloned()
    }
    fn hold(map: &Mutex<HashMap<String, Arc<Gate>>>, title: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        map.lock()
            .unwrap()
            .insert(title.to_string(), Arc::clone(&gate));
        gate
    }
}

#[derive(Clone)]
struct FakeStages(Arc<Fake>);

/// A prepared or downloaded package. Dropping it stands for deleting its
/// temp tree.
struct Payload {
    title: String,
    fake: Arc<Fake>,
}

impl Drop for Payload {
    fn drop(&mut self) {
        if let Some(gate) = Fake::gate(&self.fake.hold_drop, &self.title) {
            self.fake.record(format!("dropping {}", self.title));
            gate.pass(&CancelToken::new());
            self.fake.record(format!("dropped {}", self.title));
        }
    }
}

impl FakeStages {
    fn new(free: u64) -> Self {
        let dir = TempDir::new().unwrap();
        let fake = Fake {
            packages: dir.path().join("packages"),
            dir: Some(dir),
            ..Fake::default()
        };
        fake.free.store(free, Ordering::SeqCst);
        Self(Arc::new(fake))
    }
    /// Temp and packages folders on separate filesystems.
    fn split(temp: u64, packages: u64) -> Self {
        let stages = Self::new(0);
        *stages.0.split.lock().unwrap() = Some((temp, packages));
        stages
    }
    fn size(&self, title: &str, bytes: u64) -> &Self {
        self.0
            .sizes
            .lock()
            .unwrap()
            .insert(title.to_string(), bytes);
        self
    }
}

impl Stages for FakeStages {
    type Prepared = (Payload, u64);
    type Downloaded = Payload;

    fn temp_dir(&self) -> &Path {
        self.0.dir.as_ref().unwrap().path()
    }

    fn packages_root(&self) -> &Path {
        &self.0.packages
    }

    fn capacity(&self) -> ManagerResult<Capacity> {
        self.0.free_reads.fetch_add(1, Ordering::SeqCst);
        let held = self.0.hold_free_read.lock().unwrap().clone();
        if let Some(gate) = held {
            gate.pass(&CancelToken::new());
        }
        Ok(match *self.0.split.lock().unwrap() {
            Some((temp, packages)) => Capacity::Split { temp, packages },
            None => Capacity::Shared {
                free: self.0.free.load(Ordering::SeqCst),
            },
        })
    }

    fn prepare(&self, metadata: &PackageMetadata) -> ManagerResult<(Payload, u64)> {
        let size = *self
            .0
            .sizes
            .lock()
            .unwrap()
            .get(&metadata.title)
            .unwrap_or(&1);
        self.0.record(format!("prepared {}", metadata.title));
        let payload = Payload {
            title: metadata.title.clone(),
            fake: Arc::clone(&self.0),
        };
        Ok((payload, size))
    }

    fn download_size(&self, prepared: &(Payload, u64)) -> u64 {
        prepared.1
    }

    fn download(
        &self,
        (payload, _): (Payload, u64),
        cancel: &CancelToken,
        _progress: DownloadProgressCallback,
    ) -> ManagerResult<Payload> {
        let title = payload.title.clone();
        self.0.record(format!("download started {title}"));
        self.0.maybe_panic(&title, "download");
        if self
            .0
            .cancel_during_download
            .lock()
            .unwrap()
            .contains(&title)
        {
            cancel.cancel();
        }
        let cancel = if self.0.ignore_cancel.lock().unwrap().contains(&title) {
            &CancelToken::new()
        } else {
            cancel
        };
        if let Some(gate) = Fake::gate(&self.0.hold_download, &title) {
            if !gate.pass(cancel) {
                return Err(ManagerError::Cancelled);
            }
        }
        if self.0.fail_download.lock().unwrap().contains(&title) {
            return Err(ManagerError::DownloadFailed {
                url: title,
                reason: "connection reset".into(),
            });
        }
        self.0.record(format!("downloaded {title}"));
        Ok(payload)
    }

    fn install(&self, payload: Payload, ctx: &dyn InstallContext) -> ManagerResult<InstallResult> {
        let title = payload.title.clone();
        ctx.stage(InstallStage::Extracting);
        let cancel = if self.0.ignore_cancel.lock().unwrap().contains(&title) {
            &CancelToken::new()
        } else {
            ctx.cancel_token()
        };
        if let Some(gate) = Fake::gate(&self.0.hold_install, &title) {
            if !gate.pass(cancel) {
                return Err(ManagerError::Cancelled);
            }
        }
        if !ctx.begin_swap() {
            return Err(ManagerError::Cancelled);
        }
        ctx.stage(InstallStage::Installing);
        self.0.maybe_panic(&title, "install");
        if let Some(gate) = Fake::gate(&self.0.hold_swap, &title) {
            gate.pass(&CancelToken::new()); // the swap ignores cancellation
        }
        self.0.record(format!("swapped {title}")); // before end_swap can wake a waiter
        if !self.0.skip_end_swap.lock().unwrap().contains(&title) {
            ctx.end_swap();
        }
        if let Some(gate) = Fake::gate(&self.0.hold_after_swap, &title) {
            gate.pass(&CancelToken::new()); // nor does the cleanup after it
        }
        self.0.record(format!("installed {title}"));
        drop(payload);
        Ok(install_result(&title))
    }

    fn sweep(&self) {
        self.0.record("sweep started".into());
        let held = self.0.hold_sweep.lock().unwrap().clone();
        if let Some(gate) = held {
            gate.pass(&CancelToken::new());
        }
        if self.0.panic_in_sweep.load(Ordering::SeqCst) {
            panic!("the sweep blew up");
        }
        lock::sweep(self.temp_dir(), self.packages_root());
        self.0.record("swept".into());
    }

    fn remove(&self, region: &str, _package_type: PackageType) -> ManagerResult<()> {
        if let Some(gate) = Fake::gate(&self.0.hold_remove, region) {
            gate.pass(&CancelToken::new()); // a started remove ignores cancellation
        }
        self.0.record(format!("removed {region}"));
        Ok(())
    }
}

/// Every event as (job, text).
#[derive(Default)]
struct Events(Mutex<Vec<(JobId, String)>>);

impl Events {
    fn of(&self, id: JobId) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(j, _)| *j == id)
            .map(|(_, e)| e.clone())
            .collect()
    }
}

impl QueueObserver for Events {
    fn on_event(&self, id: JobId, event: &JobEvent<'_>) {
        self.0.lock().unwrap().push((id, describe(event)));
    }
}

/// An event as the tests name it.
fn describe(event: &JobEvent<'_>) -> String {
    match event {
        JobEvent::Queued(s) => format!("queued {}", s.region),
        JobEvent::Preparing => "preparing".into(),
        JobEvent::WaitingForSpace { .. } => "waiting".into(),
        JobEvent::Downloading(_) => "downloading".into(),
        JobEvent::Downloaded => "downloaded".into(),
        JobEvent::Installing(stage) => format!("installing {}", stage.name()),
        JobEvent::Removing => "removing".into(),
        JobEvent::Finished(o) => format!("finished {}", outcome_name(o)),
    }
}

fn install_result(title: &str) -> InstallResult {
    InstallResult {
        region: title.to_string(),
        package_type: PackageType::Ortho,
        version: semver::Version::new(1, 0, 0),
        install_path: PathBuf::new(),
        bytes_downloaded: 0,
        files_extracted: 0,
    }
}

fn outcome_name(outcome: &JobOutcome) -> &'static str {
    match outcome {
        JobOutcome::Installed(_) => "installed",
        JobOutcome::Removed => "removed",
        JobOutcome::Cancelled => "cancelled",
        JobOutcome::Failed(_) => "failed",
    }
}

fn meta(title: &str) -> PackageMetadata {
    PackageMetadata {
        spec_version: semver::Version::new(1, 0, 0),
        title: title.to_string(),
        package_version: semver::Version::new(1, 0, 0),
        published_at: chrono::Utc::now(),
        package_type: PackageType::Ortho,
        mountpoint: xearthlayer_package::package_mountpoint(title, PackageType::Ortho),
        parts: vec![],
        filename: format!("{title}.tar.gz"),
    }
}

/// Poll `condition` for up to 5 s.
fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn start(stages: &FakeStages) -> (InstallQueue<FakeStages>, Arc<Events>) {
    let events = Arc::new(Events::default());
    let queue = InstallQueue::start(stages.clone(), events.clone()).unwrap();
    (queue, events)
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_second_queue_on_the_same_temp_directory_is_refused() {
    let stages = FakeStages::new(u64::MAX);
    let (_queue, _) = start(&stages);
    let second = InstallQueue::start(stages.clone(), Arc::new(Events::default()));
    assert!(matches!(second, Err(ManagerError::QueueBusy { .. })));
}

/// A UI keeps its job rows across queues, so an id never repeats.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn ids_never_repeat_across_queues() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, _) = start(&stages);
    let first = queue.submit(Job::Install(meta("A"))).unwrap();
    queue.wait_idle();
    drop(queue);

    let (queue, _) = start(&stages);
    let second = queue.submit(Job::Install(meta("A"))).unwrap();
    queue.wait_idle();
    assert_ne!(first, second);
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn starting_a_queue_sweeps_what_a_killed_run_left_behind() {
    let stages = FakeStages::new(u64::MAX);
    let leftover = stages.temp_dir().join("install_eu_ortho_1.0.0");
    std::fs::create_dir_all(&leftover).unwrap();
    let (queue, _) = start(&stages);
    // The sweep runs on the queue's thread before its first job.
    queue.submit(remove_eu()).unwrap();
    queue.wait_idle();
    assert!(!leftover.exists());
}

/// A sweep can delete whole packages, so `start` does not wait for it,
/// and no job, install or remove, starts until it is done.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn start_returns_at_once_and_no_job_starts_until_the_sweep_is_done() {
    let stages = FakeStages::new(u64::MAX);
    let held = Arc::new(Gate::default());
    *stages.0.hold_sweep.lock().unwrap() = Some(Arc::clone(&held));
    let (queue, events) = start(&stages);
    let held = OpenOnDrop(held);
    let install = queue.submit(Job::Install(meta("A"))).unwrap();
    let removal = queue.submit(remove_eu()).unwrap();
    eventually("the sweep started", || stages.0.logged("sweep started"));

    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(events.of(install), ["queued A"]);
    assert_eq!(events.of(removal), ["queued EU"]);

    drop(held);
    queue.wait_idle();
    let log = stages.0.log.lock().unwrap().clone();
    let at = |line: &str| log.iter().position(|l| l == line).unwrap();
    assert!(at("swept") < at("prepared A"), "{log:?}");
    assert!(at("swept") < at("removed EU"), "{log:?}");
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_panicking_sweep_does_not_wedge_the_queue() {
    let stages = FakeStages::new(u64::MAX);
    stages.0.panic_in_sweep.store(true, Ordering::SeqCst);
    let (queue, _) = start(&stages);
    let results = queue.install_batch(vec![meta("A")]);
    assert!(results[0].is_ok(), "{:?}", results[0]);
    assert!(queue.submit(remove_eu()).is_ok());
    queue.wait_idle();
    assert!(stages.0.logged("removed EU"));
}

/// The sweep cannot be cut short, so dropping a queue still sweeping does
/// not join it; the lock stays held until the sweep is done.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn dropping_a_queue_still_sweeping_returns_and_keeps_its_lock_until_the_sweep_ends() {
    let stages = FakeStages::new(u64::MAX);
    let held = Arc::new(Gate::default());
    *stages.0.hold_sweep.lock().unwrap() = Some(Arc::clone(&held));
    let (queue, events) = start(&stages);
    let held = OpenOnDrop(held);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("the sweep started", || stages.0.logged("sweep started"));

    let dropper = std::thread::spawn(move || drop(queue));
    eventually("drop returns", || dropper.is_finished());
    assert_eq!(events.of(a).last().unwrap(), "finished cancelled");
    let second = InstallQueue::start(stages.clone(), Arc::new(Events::default()));
    assert!(matches!(second, Err(ManagerError::QueueBusy { .. })));

    drop(held);
    eventually("the sweep releases the lock", || {
        InstallQueue::start(stages.clone(), Arc::new(Events::default())).is_ok()
    });
    assert!(!stages.0.logged("prepared A"));
}

/// Item 1: the network never waits for the disk.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn downloads_run_ahead_while_an_install_is_held() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, _) = start(&stages);
    for title in ["A", "B", "C", "D"] {
        queue.submit(Job::Install(meta(title))).unwrap();
    }

    eventually("B, C and D downloaded", || {
        ["B", "C", "D"]
            .iter()
            .all(|t| stages.0.logged(&format!("downloaded {t}")))
    });
    assert!(!stages.0.logged("installed A"));

    held.open();
    queue.wait_idle();
    let installs: Vec<String> = stages
        .0
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("installed"))
        .cloned()
        .collect();
    assert_eq!(
        installs,
        ["installed A", "installed B", "installed C", "installed D"]
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_download_waits_for_space_and_starts_when_an_install_frees_it() {
    // A's and B's parts fill 90 of the 100 temp bytes; C's 60 fit once A
    // has installed and its parts are gone.
    let stages = FakeStages::split(100, 10_000);
    stages.size("A", 50).size("B", 40).size("C", 60);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    let ids: Vec<JobId> = ["A", "B", "C"]
        .iter()
        .map(|t| queue.submit(Job::Install(meta(t))).unwrap())
        .collect();

    eventually("C waiting", || {
        events.of(ids[2]).contains(&"waiting".to_string())
    });
    assert!(!stages.0.logged("downloaded C"));

    held.open();
    queue.wait_idle();
    assert!(stages.0.logged("installed C"));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_package_that_cannot_fit_alone_fails_and_the_rest_continue() {
    let stages = FakeStages::new(199);
    stages.size("A", 50).size("B", 10);
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("B")]);

    match &results[0] {
        Err(ManagerError::InsufficientDiskSpace {
            required_bytes,
            available_bytes,
            ..
        }) => {
            assert_eq!((*required_bytes, *available_bytes), (200, 199));
        }
        other => panic!("expected InsufficientDiskSpace, got {other:?}"),
    }
    assert!(results[1].is_ok(), "{:?}", results[1]);
    assert!(
        !stages.0.logged("downloaded A"),
        "nothing downloads for a package that cannot fit"
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_package_the_packages_disk_cannot_hold_fails_before_downloading_and_the_rest_install() {
    let stages = FakeStages::split(1_000, 200);
    stages.size("A", 50).size("B", 50);
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("B")]);

    assert!(results[0].is_ok(), "{:?}", results[0]);
    match &results[1] {
        Err(ManagerError::InsufficientDiskSpace {
            path,
            required_bytes,
            available_bytes,
        }) => {
            assert_eq!(path, stages.packages_root());
            assert_eq!((*required_bytes, *available_bytes), (300, 200));
        }
        other => panic!("expected InsufficientDiskSpace, got {other:?}"),
    }
    assert!(!stages.0.logged("downloaded B"));
}

/// A tree installed earlier in the busy period still takes up the packages
/// disk, so a package submitted after it installs is charged for it.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_tree_installed_earlier_in_the_busy_period_stays_charged() {
    let stages = FakeStages::split(1_000, 200);
    stages.size("A", 50).size("B", 1).size("C", 50);
    // B keeps the queue busy, so the capacity is not read again. A and B
    // go in under one lock, so A cannot finish while the queue is idle.
    let held = Fake::hold(&stages.0.hold_download, "B");
    let (queue, _) = start(&stages);
    let _open = OpenOnDrop(Arc::clone(&held));
    let ids = queue.submit_batch(vec![meta("A"), meta("B")]);
    let a = *ids[0].as_ref().unwrap();
    assert!(matches!(
        queue.wait_for(&[a])[..],
        [JobOutcome::Installed(_)]
    ));

    let c = queue.submit(Job::Install(meta("C"))).unwrap();
    held.open();

    // 150 installed + B's 3 + C's 150 = 303.
    match &queue.wait_for(&[c])[..] {
        [JobOutcome::Failed(ManagerError::InsufficientDiskSpace {
            path,
            required_bytes,
            available_bytes,
        })] => {
            assert_eq!(path, stages.packages_root());
            assert_eq!((*required_bytes, *available_bytes), (303, 200));
        }
        other => panic!("expected InsufficientDiskSpace, got {other:?}"),
    }
    assert!(!stages.0.logged("downloaded C"));
    assert_eq!(
        stages.0.free_reads.load(Ordering::SeqCst),
        1,
        "one busy period"
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_remove_overtakes_a_download_waiting_for_space() {
    // A's parts (50) plus B's (50) are one more than the temp disk holds.
    let stages = FakeStages::split(99, 10_000);
    stages.size("A", 50).size("B", 50);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    eventually("B waiting", || {
        events.of(b).contains(&"waiting".to_string())
    });
    let removal = queue
        .submit(Job::Remove {
            region: "EU".into(),
            package_type: PackageType::Ortho,
        })
        .unwrap();

    held.open();
    queue.wait_idle();
    let log = stages.0.log.lock().unwrap().clone();
    let at = |line: &str| log.iter().position(|l| l == line).unwrap();
    assert!(at("removed EU") < at("installed B"), "{log:?}");
    assert_eq!(events.of(removal).last().unwrap(), "finished removed");
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_second_job_for_the_same_package_is_refused() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, _) = start(&stages);
    queue.submit(Job::Install(meta("A"))).unwrap();

    let again = queue.submit(Job::Install(meta("A")));
    let remove = queue.submit(Job::Remove {
        region: "A".into(),
        package_type: PackageType::Ortho,
    });

    assert!(
        matches!(again, Err(ManagerError::AlreadyQueued { .. })),
        "{again:?}"
    );
    assert!(
        matches!(remove, Err(ManagerError::AlreadyQueued { .. })),
        "{remove:?}"
    );
    held.open();
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_job_reports_its_events_in_order() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, events) = start(&stages);
    let id = queue.submit(Job::Install(meta("A"))).unwrap();
    queue.wait_idle();

    assert_eq!(
        events.of(id),
        [
            "queued A",
            "preparing",
            "downloaded",
            "installing Extracting",
            "installing Installing",
            "finished installed"
        ]
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn install_batch_returns_results_in_order_and_isolates_failures() {
    let stages = FakeStages::new(u64::MAX);
    stages.0.fail_download.lock().unwrap().insert("B".into());
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("B"), meta("C")]);

    assert_eq!(results[0].as_ref().unwrap().region, "A");
    assert!(matches!(
        results[1],
        Err(ManagerError::DownloadFailed { .. })
    ));
    assert_eq!(results[2].as_ref().unwrap().region, "C");
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn free_space_is_read_again_after_the_queue_goes_idle() {
    let stages = FakeStages::new(100);
    stages.size("A", 50).size("B", 50);
    let (queue, _) = start(&stages);
    assert!(
        queue.install_batch(vec![meta("A")])[0].is_err(),
        "200 > 100"
    );

    stages.0.free.store(1_000, Ordering::SeqCst);
    assert!(queue.install_batch(vec![meta("B")])[0].is_ok());
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn take_finished_hands_over_each_outcome_once() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, _) = start(&stages);
    let id = queue.submit(Job::Install(meta("A"))).unwrap();
    queue.wait_idle();

    let finished = queue.take_finished();
    assert!(matches!(finished.get(&id), Some(JobOutcome::Installed(_))));
    assert!(queue.take_finished().is_empty());
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn dropping_the_queue_cancels_queued_work_and_returns() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_download, "A");
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    eventually("A downloading", || {
        events.of(a).contains(&"preparing".to_string())
    });

    drop(queue); // must not hang: the held download sees its token

    assert_eq!(events.of(a).last().unwrap(), "finished cancelled");
    assert_eq!(events.of(b).last().unwrap(), "finished cancelled");
    drop(held);
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_download_that_finishes_during_shutdown_still_reports_cancelled() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_download, "A");
    stages.0.ignore_cancel.lock().unwrap().insert("A".into());
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    // Past admission and inside the download, so only the gate holds it.
    eventually("A downloading", || stages.0.logged("download started A"));

    let dropper = std::thread::spawn(move || drop(queue));
    // B finishes inside `drop`, after the queue is marked as shutting down,
    // and the installer leaves as soon as it sees that.
    eventually("B cancelled", || {
        events.of(b).last().map(String::as_str) == Some("finished cancelled")
    });
    held.open();
    dropper.join().unwrap();

    assert!(stages.0.logged("downloaded A"));
    assert_eq!(events.of(a).last().unwrap(), "finished cancelled");
}

fn assert_panicked(result: &ManagerResult<InstallResult>, expected: &str) {
    match result {
        Err(ManagerError::Panicked { stage, message }) => {
            assert_eq!(*stage, expected);
            assert!(message.contains("blew up"), "{message}");
        }
        other => panic!("expected Panicked in {expected}, got {other:?}"),
    }
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_panicking_install_fails_its_job_and_the_queue_carries_on() {
    let stages = FakeStages::new(u64::MAX);
    stages
        .0
        .panic_in
        .lock()
        .unwrap()
        .insert("A".into(), "install");
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("B")]);

    assert_panicked(&results[0], "install");
    assert_eq!(results[1].as_ref().unwrap().region, "B");
    assert!(
        !queue.shared.lock().swapping,
        "a panic mid-swap clears the flag"
    );
    queue.submit(Job::Install(meta("C"))).unwrap();
    queue.wait_idle();
    assert!(stages.0.logged("installed C"));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_panicking_download_fails_its_job_and_the_next_download_runs() {
    let stages = FakeStages::new(u64::MAX);
    stages
        .0
        .panic_in
        .lock()
        .unwrap()
        .insert("A".into(), "download");
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("B")]);

    assert_panicked(&results[0], "download");
    assert_eq!(results[1].as_ref().unwrap().region, "B");
    queue.wait_idle();
}

/// Panics on the events every job passes through on its way to finishing.
struct PanickingObserver;

impl QueueObserver for PanickingObserver {
    fn on_event(&self, _id: JobId, event: &JobEvent<'_>) {
        if matches!(event, JobEvent::Downloaded | JobEvent::Finished(_)) {
            panic!("observer blew up");
        }
    }
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_panicking_observer_does_not_stop_the_queue() {
    let stages = FakeStages::new(u64::MAX);
    let queue = InstallQueue::start(stages.clone(), Arc::new(PanickingObserver)).unwrap();

    let results = queue.install_batch(vec![meta("A"), meta("B")]);

    assert!(results.iter().all(Result::is_ok), "{results:?}");
    queue.wait_idle();
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn free_space_is_read_once_per_busy_period() {
    // Each package's parts fill the whole temp disk, so every download after
    // the first is admitted only once the install ahead of it has finished.
    let stages = FakeStages::split(50, 10_000);
    stages
        .size("A", 50)
        .size("B", 50)
        .size("C", 50)
        .size("D", 50);
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("B"), meta("C")]);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(stages.0.free_reads.load(Ordering::SeqCst), 1);

    assert!(queue.install_batch(vec![meta("D")])[0].is_ok());
    assert_eq!(
        stages.0.free_reads.load(Ordering::SeqCst),
        2,
        "read again after idle"
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_a_queued_job_finishes_it_without_preparing_it() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_download, "A");
    let (queue, events) = start(&stages);
    queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();

    assert_eq!(queue.cancel(b), CancelResult::Cancelled);

    assert_eq!(events.of(b), ["queued B", "finished cancelled"]);
    held.open();
    queue.wait_idle();
    assert!(!stages.0.logged("prepared B"));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_a_download_waiting_for_space_releases_it() {
    let stages = FakeStages::split(99, 10_000);
    stages.size("A", 50).size("B", 50).size("C", 10);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    eventually("B waiting", || {
        events.of(b).contains(&"waiting".to_string())
    });

    assert_eq!(queue.cancel(b), CancelResult::Cancelled);

    eventually("B finished", || {
        events.of(b).last().map(String::as_str) == Some("finished cancelled")
    });
    queue.submit(Job::Install(meta("C"))).unwrap(); // 50 + 10 = 60 fits once B is gone
    eventually("C downloaded", || stages.0.logged("downloaded C"));
    held.open();
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_a_running_download_stops_it() {
    let stages = FakeStages::new(u64::MAX);
    let _held = Fake::hold(&stages.0.hold_download, "A");
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A preparing", || {
        events.of(a).contains(&"preparing".to_string())
    });

    assert_eq!(queue.cancel(a), CancelResult::Cancelled);

    assert!(matches!(queue.wait_for(&[a])[0], JobOutcome::Cancelled));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_a_downloaded_job_skips_its_install() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    eventually("B downloaded", || {
        events.of(b).contains(&"downloaded".to_string())
    });

    assert_eq!(queue.cancel(b), CancelResult::Cancelled);

    held.open();
    queue.wait_idle();
    assert!(!stages.0.logged("installed B"));
}

/// #500: a download that completes after its job was cancelled (its last
/// part arriving just as the cancel lands) ends as Cancelled at once, its
/// temp tree deleted first, instead of joining the install queue and
/// reporting only when the installer reaches it.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_download_that_finishes_after_its_cancel_is_not_queued_for_install() {
    let stages = FakeStages::new(u64::MAX);
    let install_x = Fake::hold(&stages.0.hold_install, "X");
    let download_a = Fake::hold(&stages.0.hold_download, "A");
    stages.0.ignore_cancel.lock().unwrap().insert("A".into());
    Fake::hold(&stages.0.hold_drop, "A").open(); // logs A's temp-tree delete
    let (queue, events) = start(&stages);
    let x = queue.submit(Job::Install(meta("X"))).unwrap();
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A downloading", || stages.0.logged("download started A"));

    assert_eq!(queue.cancel(a), CancelResult::Cancelled);
    download_a.open(); // the download completes anyway
    let queue = Arc::new(queue);
    let waiter = {
        let queue = Arc::clone(&queue);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(queue.wait_for(&[a])).unwrap());
        rx
    };

    // X's install is still held, so A cannot have waited for the installer.
    let outcome = waiter
        .recv_timeout(Duration::from_secs(5))
        .expect("A was queued behind X's install instead of ending as Cancelled");
    assert!(matches!(outcome[0], JobOutcome::Cancelled), "{outcome:?}");
    assert!(stages.0.logged("downloaded A"));
    assert!(
        stages.0.logged("dropped A"),
        "A finished before its temp tree was deleted"
    );
    assert!(!events.of(a).contains(&"downloaded".to_string()));

    install_x.open();
    queue.wait_for(&[x]);
    assert!(!stages.0.logged("installed A"));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_an_install_before_its_swap_leaves_nothing_installed() {
    let stages = FakeStages::new(u64::MAX);
    let _held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A extracting", || {
        events.of(a).contains(&"installing Extracting".to_string())
    });

    assert_eq!(queue.cancel(a), CancelResult::Cancelled);

    assert!(matches!(queue.wait_for(&[a])[0], JobOutcome::Cancelled));
    assert!(!stages.0.logged("installed A"));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_swap_cannot_be_cancelled_and_completes() {
    let stages = FakeStages::new(u64::MAX);
    let swap = Fake::hold(&stages.0.hold_swap, "A");
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A swapping", || {
        events.of(a).contains(&"installing Installing".to_string())
    });

    assert_eq!(queue.cancel(a), CancelResult::TooLate);

    swap.open();
    assert!(matches!(queue.wait_for(&[a])[0], JobOutcome::Installed(_)));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn an_unknown_job_cannot_be_cancelled() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, _) = start(&stages);
    assert_eq!(queue.cancel(JobId(999)), CancelResult::Unknown);
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancel_all_cancels_every_unfinished_job() {
    let stages = FakeStages::new(u64::MAX);
    let _held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    let ids: Vec<JobId> = ["A", "B", "C"]
        .iter()
        .map(|t| queue.submit(Job::Install(meta(t))).unwrap())
        .collect();
    eventually("A extracting", || {
        events
            .of(ids[0])
            .contains(&"installing Extracting".to_string())
    });

    queue.canceller().cancel_all();

    assert!(queue
        .wait_for(&ids)
        .iter()
        .all(|o| matches!(o, JobOutcome::Cancelled)));
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn abandoning_returns_without_waiting_for_a_slow_install() {
    let stages = FakeStages::new(u64::MAX);
    // An install that ignores its token, like a long temp-directory delete.
    let stuck = Fake::hold(&stages.0.hold_install, "A");
    stages.0.ignore_cancel.lock().unwrap().insert("A".into());
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A extracting", || {
        events.of(a).contains(&"installing Extracting".to_string())
    });

    queue.canceller().abandon();
    let begun = Instant::now();
    let outcomes = queue.wait_for(&[a]);
    drop(queue); // abandoned: does not join

    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(matches!(outcomes[0], JobOutcome::Cancelled));
    stuck.open();
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn an_abandoned_queue_keeps_its_lock_until_its_detached_threads_finish() {
    let stages = FakeStages::new(u64::MAX);
    let stuck = Fake::hold(&stages.0.hold_install, "A");
    stages.0.ignore_cancel.lock().unwrap().insert("A".into());
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A extracting", || {
        events.of(a).contains(&"installing Extracting".to_string())
    });
    queue.canceller().abandon();
    queue.wait_for(&[a]);
    drop(queue); // abandoned: does not join, the install is still running

    let second = InstallQueue::start(stages.clone(), Arc::new(Events::default()));
    assert!(matches!(second, Err(ManagerError::QueueBusy { .. })));

    stuck.open();
    eventually("the detached threads release the lock", || {
        InstallQueue::start(stages.clone(), Arc::new(Events::default())).is_ok()
    });
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn abandoning_still_waits_for_a_swap_in_progress() {
    let stages = FakeStages::new(u64::MAX);
    let swap = Fake::hold(&stages.0.hold_swap, "A");
    // Held so the job is still unfinished when the swap ends: abandoning
    // waits for the renames, not for the cleanup after them.
    let cleanup = Fake::hold(&stages.0.hold_after_swap, "A");
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A swapping", || {
        events.of(a).contains(&"installing Installing".to_string())
    });
    let opener = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        swap.open();
    });

    queue.canceller().abandon();
    let outcomes = queue.wait_for(&[a]);

    assert!(
        stages.0.logged("swapped A"),
        "returned before the swap ended"
    );
    assert!(
        matches!(outcomes[0], JobOutcome::Cancelled),
        "{:?}",
        outcomes[0]
    );
    opener.join().unwrap();
    cleanup.open();
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_submit_after_abandoning_is_refused() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, _) = start(&stages);

    queue.canceller().abandon();

    let refused = queue.submit(Job::Install(meta("A")));
    assert!(
        matches!(refused, Err(ManagerError::QueueClosed)),
        "{refused:?}"
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_batch_refuses_a_duplicate_per_package_and_installs_the_rest() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, _) = start(&stages);

    let results = queue.install_batch(vec![meta("A"), meta("A"), meta("B")]);

    assert_eq!(results[0].as_ref().unwrap().region, "A");
    assert!(
        matches!(results[1], Err(ManagerError::AlreadyQueued { .. })),
        "{:?}",
        results[1]
    );
    assert_eq!(results[2].as_ref().unwrap().region, "B");
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn abandoning_does_not_wait_for_the_cleanup_after_a_swap() {
    let stages = FakeStages::new(u64::MAX);
    let cleanup = Fake::hold(&stages.0.hold_after_swap, "A");
    let (queue, _) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A swapped", || stages.0.logged("swapped A"));

    assert_eq!(queue.cancel(a), CancelResult::TooLate, "still swapping");
    queue.canceller().abandon();
    let begun = Instant::now();
    let outcomes = queue.wait_for(&[a]);

    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(matches!(outcomes[0], JobOutcome::Cancelled));
    cleanup.open();
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn an_install_that_never_ends_its_swap_clears_it_on_return() {
    let stages = FakeStages::new(u64::MAX);
    stages.0.skip_end_swap.lock().unwrap().insert("A".into());
    let (queue, _) = start(&stages);

    assert!(queue.install_batch(vec![meta("A")])[0].is_ok());

    assert!(!queue.shared.lock().swapping);
}

/// Sets up A installing (held) and B downloaded behind it, with dropping
/// B's payload held. Returns the queue, both ids and B's drop gate.
fn a_downloaded_payload_held_in_its_drop(
    stages: &FakeStages,
) -> (Arc<InstallQueue<FakeStages>>, [JobId; 2], OpenOnDrop) {
    Fake::hold(&stages.0.hold_install, "A");
    let gate = OpenOnDrop(Fake::hold(&stages.0.hold_drop, "B"));
    let (queue, events) = start(stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    eventually("B downloaded", || {
        events.of(b).contains(&"downloaded".to_string())
    });
    (Arc::new(queue), [a, b], gate)
}

/// Runs `wait_for` on its own thread. The receiver yields whether B's
/// payload had been dropped by the time it returned.
fn wait_on_a_thread(
    queue: &Arc<InstallQueue<FakeStages>>,
    stages: &FakeStages,
    ids: [JobId; 2],
) -> std::sync::mpsc::Receiver<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    let queue = Arc::clone(queue);
    let stages = stages.clone();
    std::thread::spawn(move || {
        let outcomes = queue.wait_for(&ids);
        assert!(outcomes.iter().all(|o| matches!(o, JobOutcome::Cancelled)));
        let _ = tx.send(stages.0.logged("dropped B"));
    });
    rx
}

/// The first Ctrl+C must clean temp: a cancelled job whose download was
/// waiting to install finishes only once its temp tree is deleted.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_waits_for_a_downloaded_package_to_be_deleted() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, ids, gate) = a_downloaded_payload_held_in_its_drop(&stages);
    let canceller = queue.canceller();
    let cancelling = std::thread::spawn(move || canceller.cancel_all());
    eventually("B's payload is being dropped", || {
        stages.0.logged("dropping B")
    });

    let waited = wait_on_a_thread(&queue, &stages, ids);

    assert!(
        waited.recv_timeout(Duration::from_millis(200)).is_err(),
        "wait_for returned before the temp tree was deleted"
    );
    drop(gate);
    assert!(
        waited.recv_timeout(Duration::from_secs(5)).unwrap(),
        "wait_for returned before the payload was dropped"
    );
    cancelling.join().unwrap();
}

/// A second Ctrl+C quits at once: abandoning does not wait for the delete.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn abandoning_does_not_wait_for_a_downloaded_package_to_be_deleted() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, ids, gate) = a_downloaded_payload_held_in_its_drop(&stages);
    let canceller = queue.canceller();
    let abandoning = std::thread::spawn(move || canceller.abandon());
    eventually("B's payload is being dropped", || {
        stages.0.logged("dropping B")
    });

    let waited = wait_on_a_thread(&queue, &stages, ids);

    assert!(
        !waited.recv_timeout(Duration::from_secs(5)).unwrap(),
        "an abandoned wait_for returns while the delete still runs"
    );
    drop(gate);
    abandoning.join().unwrap();
}

/// Abandoning returns to its caller at once: the delete runs elsewhere, so
/// a UI that abandons keeps drawing and can leave.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn abandon_returns_while_a_downloaded_package_is_still_being_deleted() {
    let stages = FakeStages::new(u64::MAX);
    let (queue, _ids, gate) = a_downloaded_payload_held_in_its_drop(&stages);
    let canceller = queue.canceller();
    let (tx, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        canceller.abandon();
        let _ = tx.send(());
    });

    assert!(
        returned.recv_timeout(Duration::from_secs(5)).is_ok(),
        "abandon waited for the delete"
    );
    eventually("B's payload is being dropped", || {
        stages.0.logged("dropping B")
    });
    assert!(!stages.0.logged("dropped B"), "the delete is still held");
    drop(gate);
    eventually("B's payload dropped", || stages.0.logged("dropped B"));
}

/// The same holds for a job cancelled while it waits for space: its
/// prepared package owns a temp directory too.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_a_download_waiting_for_space_waits_for_its_temp_directory() {
    let stages = FakeStages::split(99, 10_000);
    stages.size("A", 50).size("B", 50);
    Fake::hold(&stages.0.hold_install, "A");
    let held_drop = Fake::hold(&stages.0.hold_drop, "B");
    let (queue, events) = start(&stages);
    let queue = Arc::new(queue);
    // Declared after the queue, so on a failure it opens before the queue's
    // drop joins the downloader held at it.
    let gate = OpenOnDrop(held_drop);
    queue.submit(Job::Install(meta("A"))).unwrap();
    let b = queue.submit(Job::Install(meta("B"))).unwrap();
    eventually("B waiting", || {
        events.of(b).contains(&"waiting".to_string())
    });

    assert_eq!(queue.cancel(b), CancelResult::Cancelled);
    eventually("B's payload is being dropped", || {
        stages.0.logged("dropping B")
    });
    let (tx, waited) = std::sync::mpsc::channel();
    let waiter = Arc::clone(&queue);
    let logged = stages.clone();
    std::thread::spawn(move || {
        waiter.wait_for(&[b]);
        let _ = tx.send(logged.0.logged("dropped B"));
    });

    assert!(
        waited.recv_timeout(Duration::from_millis(200)).is_err(),
        "wait_for returned before the temp directory was deleted"
    );
    drop(gate);
    assert!(waited.recv_timeout(Duration::from_secs(5)).unwrap());
}

/// The store keys packages by folder name, which ignores case, so the
/// duplicate guard must too.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_job_for_the_same_package_in_another_case_is_refused() {
    let stages = FakeStages::new(u64::MAX);
    let _held = OpenOnDrop(Fake::hold(&stages.0.hold_download, "eu"));
    let (queue, _) = start(&stages);
    queue.submit(Job::Install(meta("eu"))).unwrap();

    let remove = queue.submit(Job::Remove {
        region: "EU".into(),
        package_type: PackageType::Ortho,
    });

    assert!(
        matches!(remove, Err(ManagerError::AlreadyQueued { .. })),
        "{remove:?}"
    );
}

/// Reading the free space can block on a slow filesystem, so it happens
/// outside the state lock: the queue still takes work meanwhile.
#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn reading_the_free_space_does_not_hold_the_queue() {
    let stages = FakeStages::new(u64::MAX);
    let read = Arc::new(Gate::default());
    *stages.0.hold_free_read.lock().unwrap() = Some(Arc::clone(&read));
    let (queue, _) = start(&stages);
    let queue = Arc::new(queue);
    // Declared after the queue, so on a failure it opens first.
    let read = OpenOnDrop(read);
    queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("the free space is being read", || {
        stages.0.free_reads.load(Ordering::SeqCst) == 1
    });

    let (tx, submitted) = std::sync::mpsc::channel();
    let submitter = Arc::clone(&queue);
    std::thread::spawn(move || {
        let _ = tx.send(submitter.submit(Job::Install(meta("B"))).is_ok());
    });

    assert!(
        submitted.recv_timeout(Duration::from_secs(5)).unwrap(),
        "submit waited for the free-space read"
    );
    drop(read);
    queue.wait_idle();
    assert!(stages.0.logged("installed B"));
    assert_eq!(stages.0.free_reads.load(Ordering::SeqCst), 1);
}

fn remove_eu() -> Job {
    Job::Remove {
        region: "EU".into(),
        package_type: PackageType::Ortho,
    }
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn cancelling_a_queued_remove_removes_nothing() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_install, "A");
    let (queue, events) = start(&stages);
    let a = queue.submit(Job::Install(meta("A"))).unwrap();
    eventually("A extracting", || {
        events.of(a).contains(&"installing Extracting".to_string())
    });
    let removal = queue.submit(remove_eu()).unwrap();

    assert_eq!(queue.cancel(removal), CancelResult::Cancelled);

    held.open();
    queue.wait_idle();
    assert!(!stages.0.logged("removed EU"));
    assert_eq!(events.of(removal), ["queued EU", "finished cancelled"]);
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_started_remove_cannot_be_cancelled_and_completes() {
    let stages = FakeStages::new(u64::MAX);
    let held = Fake::hold(&stages.0.hold_remove, "EU");
    let (queue, events) = start(&stages);
    // Declared after the queue, so on a failure it opens before the
    // queue's drop joins the installer held at it.
    let held = OpenOnDrop(held);
    let removal = queue.submit(remove_eu()).unwrap();
    eventually("EU removing", || {
        events.of(removal).contains(&"removing".to_string())
    });

    assert_eq!(queue.cancel(removal), CancelResult::TooLate);

    drop(held);
    assert!(matches!(queue.wait_for(&[removal])[0], JobOutcome::Removed));
    assert!(stages.0.logged("removed EU"));
}

// Unit conditions: the queue's rules called on the test thread. No queue
// thread is started and nothing waits.

use super::ledger::{Admission, DiskLedger};
use super::state::{Phase, Ready, State, Take};
use super::worker::{admit_step, after_download, AdmitStep, AfterDownload};

/// The queue's shared state over `stages`, with its lock taken and no
/// thread started.
fn shared(stages: &FakeStages, events: Arc<Events>) -> state::Shared<FakeStages> {
    let lock = lock::QueueLock::acquire(stages.temp_dir()).unwrap();
    state::Shared::new(stages.clone(), events, lock)
}

/// A queue whose threads never started: every call runs on the test thread.
fn idle_queue(stages: &FakeStages, events: Arc<Events>) -> InstallQueue<FakeStages> {
    InstallQueue {
        shared: Arc::new(shared(stages, events)),
        threads: Vec::new(),
    }
}

fn payload(stages: &FakeStages, title: &str) -> Payload {
    Payload {
        title: title.to_string(),
        fake: Arc::clone(&stages.0),
    }
}

/// Insert `job` at `phase`; a queued job also goes in the queue its kind
/// waits in.
fn insert(state: &mut State<Payload>, job: Job, phase: Phase) -> JobId {
    let id = JobId::next();
    let summary = job.summary();
    let kind = summary.kind;
    state.jobs.insert(
        id,
        state::Entry {
            job,
            summary,
            token: CancelToken::new(),
            phase,
        },
    );
    if phase == Phase::Queued {
        match kind {
            JobKind::Install => state.downloads.push_back(id),
            JobKind::Remove => state.installs.push_back((id, Ready::Remove)),
        }
    }
    id
}

fn install(title: &str) -> Job {
    Job::Install(meta(title))
}

/// An install of `title` at `phase` in `sh`'s state.
fn put(sh: &state::Shared<FakeStages>, title: &str, phase: Phase) -> JobId {
    insert(&mut sh.lock(), install(title), phase)
}

/// An install of `title`, downloaded and waiting for the installer.
fn put_downloaded(sh: &state::Shared<FakeStages>, stages: &FakeStages, title: &str) -> JobId {
    let mut state = sh.lock();
    let id = insert(&mut state, install(title), Phase::Downloaded);
    state
        .installs
        .push_back((id, Ready::Install(payload(stages, title))));
    id
}

/// Records every event in the fake's log, beside what the stages record,
/// so a test can tell what happened first.
struct LogObserver(Arc<Fake>);

impl QueueObserver for LogObserver {
    fn on_event(&self, id: JobId, event: &JobEvent<'_>) {
        self.0.record(format!("job {} {}", id.0, describe(event)));
    }
}

#[test]
fn ids_never_repeat() {
    let first = JobId::next();
    let second = JobId::next();
    assert_ne!(first, second);
    assert!(second > first);
}

#[test]
fn nothing_is_installed_before_the_sweep() {
    let mut st = State::<Payload>::new();
    let removal = insert(&mut st, remove_eu(), Phase::Queued);

    assert!(matches!(st.take_install(), Take::Wait));
    st.shutting_down = true;
    assert!(
        matches!(st.take_install(), Take::Wait),
        "not even an exit before the sweep"
    );
    assert_eq!(st.jobs[&removal].phase, Phase::Queued);
    assert_eq!(st.installs.len(), 1);
}

#[test]
fn installs_are_taken_in_the_order_they_became_ready() {
    let stages = FakeStages::new(0);
    let mut st = State::<Payload>::new();
    st.swept = true;
    let removal = insert(&mut st, remove_eu(), Phase::Queued);
    let b = insert(&mut st, install("B"), Phase::Downloaded);
    st.installs
        .push_back((b, Ready::Install(payload(&stages, "B"))));

    let Take::Job((id, Ready::Remove, _)) = st.take_install() else {
        panic!("the remove first");
    };
    assert_eq!(id, removal);
    assert_eq!(st.jobs[&removal].phase, Phase::Removing);

    let Take::Job((id, Ready::Install(downloaded), token)) = st.take_install() else {
        panic!("then the install");
    };
    assert_eq!((id, downloaded.title.as_str()), (b, "B"));
    assert_eq!(st.jobs[&b].phase, Phase::Installing);
    token.cancel();
    assert!(st.jobs[&b].token.is_cancelled(), "the entry's own token");

    assert!(matches!(st.take_install(), Take::Wait));
    st.shutting_down = true;
    assert!(matches!(st.take_install(), Take::Exit));
}

#[test]
fn work_ready_at_shutdown_is_still_taken() {
    let mut st = State::<Payload>::new();
    st.swept = true;
    st.shutting_down = true;
    let removal = insert(&mut st, remove_eu(), Phase::Queued);

    assert!(matches!(st.take_install(), Take::Job((id, ..)) if id == removal));
    assert!(matches!(st.take_install(), Take::Exit));
}

#[test]
fn downloads_are_taken_in_submission_order_until_shutdown() {
    let mut st = State::<Payload>::new();
    let a = insert(&mut st, install("A"), Phase::Queued);
    let b = insert(&mut st, install("B"), Phase::Queued);

    let Take::Job((id, metadata, token)) = st.take_download() else {
        panic!("A first");
    };
    assert_eq!((id, metadata.title.as_str()), (a, "A"));
    assert_eq!(st.jobs[&a].phase, Phase::Preparing);
    token.cancel();
    assert!(st.jobs[&a].token.is_cancelled(), "the entry's own token");

    assert!(matches!(st.take_download(), Take::Job((id, ..)) if id == b));
    assert!(matches!(st.take_download(), Take::Wait));

    let c = insert(&mut st, install("C"), Phase::Queued);
    st.shutting_down = true;
    assert!(matches!(st.take_download(), Take::Exit));
    assert_eq!(st.jobs[&c].phase, Phase::Queued);
}

#[test]
fn a_panicking_sweep_counts_as_swept() {
    let stages = FakeStages::new(0);
    stages.0.panic_in_sweep.store(true, Ordering::SeqCst);
    let sh = shared(&stages, Arc::default());

    worker::sweep(&sh);

    assert!(sh.lock().swept);
    assert!(stages.0.logged("sweep started"));
    assert!(!stages.0.logged("swept"));
}

#[test]
fn dropping_cancels_queued_work_and_detaches_an_unswept_or_abandoned_queue() {
    let mut unswept = State::<Payload>::new();
    let a = insert(&mut unswept, install("A"), Phase::Queued);
    let b = insert(&mut unswept, install("B"), Phase::Downloading);

    let down = unswept.shut_down();

    assert_eq!(down.queued, vec![a]);
    assert!(down.detach, "a sweep cannot be cut short");
    assert!(unswept.shutting_down);
    assert!(unswept.downloads.is_empty());
    assert!(unswept.jobs[&a].token.is_cancelled());
    assert!(unswept.jobs[&b].token.is_cancelled());

    let mut swept = State::<Payload>::new();
    swept.swept = true;
    assert!(!swept.shut_down().detach);

    let mut abandoned = State::<Payload>::new();
    abandoned.swept = true;
    abandoned.abandoned = true;
    assert!(abandoned.shut_down().detach);
}

#[test]
fn dropping_a_queue_finishes_its_queued_jobs_cancelled() {
    let stages = FakeStages::new(u64::MAX);
    let events = Arc::new(Events::default());
    let queue = idle_queue(&stages, events.clone());
    let queued = queue.submit(install("A")).unwrap();

    drop(queue);

    assert_eq!(events.of(queued), ["queued A", "finished cancelled"]);
}

#[test]
fn the_lock_is_held_until_the_last_holder_of_the_shared_state_goes() {
    let stages = FakeStages::new(0);
    let sh = Arc::new(shared(&stages, Arc::default()));
    let held = Arc::clone(&sh);

    drop(sh);
    assert!(matches!(
        lock::QueueLock::acquire(stages.temp_dir()),
        Err(ManagerError::QueueBusy { .. })
    ));

    drop(held);
    assert!(lock::QueueLock::acquire(stages.temp_dir()).is_ok());
}

#[test]
fn admission_moves_the_phase_and_reports_the_first_wait() {
    let (temp, packages) = (Path::new("/temp"), Path::new("/packages"));
    let mut st = State::<Payload>::new();
    st.ledger = DiskLedger::new(Capacity::Split {
        temp: 100,
        packages: 10_000,
    });
    let a = insert(&mut st, install("A"), Phase::Preparing);
    let b = insert(&mut st, install("B"), Phase::Preparing);
    let c = insert(&mut st, install("C"), Phase::Preparing);

    assert!(matches!(
        admit_step(&mut st, a, 50, false, temp, packages),
        AdmitStep::Admitted
    ));
    assert_eq!(st.jobs[&a].phase, Phase::Downloading);
    assert!(matches!(
        admit_step(&mut st, b, 40, false, temp, packages),
        AdmitStep::Admitted
    ));

    assert!(matches!(
        admit_step(&mut st, c, 60, false, temp, packages),
        AdmitStep::Wait {
            needed: 150,
            available: 100,
            first: true
        }
    ));
    assert_eq!(st.jobs[&c].phase, Phase::WaitingForSpace);
    assert!(matches!(
        admit_step(&mut st, c, 60, false, temp, packages),
        AdmitStep::Wait { first: false, .. }
    ));

    assert!(matches!(
        admit_step(&mut st, c, 60, true, temp, packages),
        AdmitStep::End(JobOutcome::Cancelled)
    ));
    st.shutting_down = true;
    assert!(matches!(
        admit_step(&mut st, c, 60, false, temp, packages),
        AdmitStep::End(JobOutcome::Cancelled)
    ));
}

#[test]
fn a_package_that_can_never_fit_names_its_filesystem() {
    let (temp, packages) = (Path::new("/temp"), Path::new("/packages"));
    let mut st = State::<Payload>::new();
    st.ledger = DiskLedger::new(Capacity::Split {
        temp: 1_000,
        packages: 200,
    });
    let a = insert(&mut st, install("A"), Phase::Preparing);
    let b = insert(&mut st, install("B"), Phase::Preparing);
    assert!(matches!(
        admit_step(&mut st, a, 50, false, temp, packages),
        AdmitStep::Admitted
    ));

    let refused = admit_step(&mut st, b, 50, false, temp, packages);
    assert!(
        matches!(&refused, AdmitStep::End(JobOutcome::Failed(ManagerError::InsufficientDiskSpace {
            path,
            required_bytes: 300,
            available_bytes: 200,
        })) if path == packages),
        "{refused:?}"
    );

    let mut small_temp = State::<Payload>::new();
    small_temp.ledger = DiskLedger::new(Capacity::Split {
        temp: 10,
        packages: 10_000,
    });
    let c = insert(&mut small_temp, install("C"), Phase::Preparing);
    let refused = admit_step(&mut small_temp, c, 50, false, temp, packages);
    assert!(
        matches!(&refused, AdmitStep::End(JobOutcome::Failed(ManagerError::InsufficientDiskSpace {
            path,
            required_bytes: 50,
            available_bytes: 10,
        })) if path == temp),
        "{refused:?}"
    );
}

#[test]
fn the_capacity_is_read_once_per_busy_period() {
    let stages = FakeStages::new(0);
    let sh = shared(&stages, Arc::default());
    let mut st = sh.lock();
    let a = insert(&mut st, install("A"), Phase::Preparing);

    st.take_capacity(Ok(Capacity::Shared { free: 100 }))
        .unwrap();
    assert!(st.capacity_known);
    st.take_capacity(Ok(Capacity::Shared { free: 1 })).unwrap();
    assert!(st.take_capacity(Err(ManagerError::Cancelled)).is_ok());

    // 25 bytes of parts and a 75-byte tree fit in the first reading only.
    assert_eq!(st.ledger.admit(a, 25), Admission::Admitted);

    sh.finish(&mut st, a, JobOutcome::Cancelled);
    assert!(!st.capacity_known, "read again once idle");
}

#[test]
fn a_capacity_that_cannot_be_read_fails_the_job() {
    let mut st = State::<Payload>::new();

    let failed = st.take_capacity(Err(ManagerError::QueueClosed));

    assert!(matches!(
        failed,
        Err(JobOutcome::Failed(ManagerError::QueueClosed))
    ));
    assert!(!st.capacity_known);
}

#[test]
fn a_finished_job_keeps_its_tree_charged_only_when_installed() {
    let stages = FakeStages::new(0);
    let sh = shared(&stages, Arc::default());
    let mut st = sh.lock();
    st.ledger = DiskLedger::new(Capacity::Shared { free: 400 });
    let a = insert(&mut st, install("A"), Phase::Downloading);
    let b = insert(&mut st, install("B"), Phase::Downloading);
    assert_eq!(st.ledger.admit(a, 100), Admission::Admitted);
    sh.finish(&mut st, a, JobOutcome::Installed(install_result("A")));

    // A's 300-byte tree stays: B's 26 bytes and its tree no longer fit.
    assert_ne!(st.ledger.admit(b, 26), Admission::Admitted);

    let mut released = State::<Payload>::new();
    released.ledger = DiskLedger::new(Capacity::Shared { free: 400 });
    let c = insert(&mut released, install("C"), Phase::Downloading);
    let d = insert(&mut released, install("D"), Phase::Downloading);
    assert_eq!(released.ledger.admit(c, 100), Admission::Admitted);
    sh.finish(&mut released, c, JobOutcome::Cancelled);
    assert_eq!(released.ledger.admit(d, 26), Admission::Admitted);
}

#[test]
fn a_remove_skips_the_downloader() {
    let mut st = State::<Payload>::new();

    let a = st.submit(install("A")).unwrap();
    let removal = st.submit(remove_eu()).unwrap();

    assert_eq!(st.downloads, [a]);
    assert_eq!(st.installs.len(), 1);
    assert!(matches!(st.installs[0], (id, Ready::Remove) if id == removal));
    assert_eq!(st.jobs[&a].phase, Phase::Queued);
    assert_eq!(st.jobs[&removal].phase, Phase::Queued);
}

#[test]
fn a_closed_queue_refuses_work() {
    let mut abandoned = State::<Payload>::new();
    abandoned.abandoned = true;
    assert!(matches!(
        abandoned.submit(install("A")),
        Err(ManagerError::QueueClosed)
    ));

    let mut shutting_down = State::<Payload>::new();
    shutting_down.shutting_down = true;
    assert!(matches!(
        shutting_down.submit(install("A")),
        Err(ManagerError::QueueClosed)
    ));
    assert!(abandoned.jobs.is_empty() && shutting_down.jobs.is_empty());
}

#[test]
fn a_submitted_job_is_reported_queued_and_a_refused_one_is_not() {
    let stages = FakeStages::new(u64::MAX);
    let events = Arc::new(Events::default());
    let queue = idle_queue(&stages, events.clone());

    let a = queue.submit(install("A")).unwrap();
    let again = queue.submit(install("A"));

    assert_eq!(events.of(a), ["queued A"]);
    assert!(matches!(again, Err(ManagerError::AlreadyQueued { .. })));
    assert_eq!(events.0.lock().unwrap().len(), 1);
}

#[test]
fn a_job_for_a_package_already_queued_in_any_case_is_held() {
    let mut st = State::<Payload>::new();
    st.submit(install("eu")).unwrap();

    assert!(st.holds(&remove_eu().summary()));
    assert!(st.holds(&install("EU").summary()));
    assert!(!st.holds(&install("NA").summary()));
    assert!(matches!(
        st.submit(remove_eu()),
        Err(ManagerError::AlreadyQueued { .. })
    ));
    assert_eq!(st.jobs.len(), 1);
}

#[test]
fn a_download_done_after_shutdown_or_its_cancel_is_not_queued() {
    let mut st = State::<Payload>::new();
    let a = insert(&mut st, install("A"), Phase::Downloading);

    assert_eq!(after_download(&st, a, false), AfterDownload::Queue);
    assert_eq!(after_download(&st, a, true), AfterDownload::CancelAfterDrop);
    assert_eq!(
        after_download(&st, JobId(u64::MAX), false),
        AfterDownload::Discard,
        "an abandon finished it meanwhile"
    );

    st.shutting_down = true;
    assert_eq!(after_download(&st, a, true), AfterDownload::Cancel);
    assert_eq!(after_download(&st, a, false), AfterDownload::Cancel);
}

/// #500: a download that completes after its job was cancelled (its last
/// part arriving as the cancel lands) drops its package, deleting its temp
/// tree, and then finishes the job Cancelled; it is never queued for the
/// installer.
#[test]
fn a_download_cancelled_as_it_completes_drops_its_package_then_finishes() {
    let stages = FakeStages::new(u64::MAX);
    Fake::hold(&stages.0.hold_drop, "A").open(); // logs A's temp-tree delete
    stages
        .0
        .cancel_during_download
        .lock()
        .unwrap()
        .insert("A".into());
    let lock = lock::QueueLock::acquire(stages.temp_dir()).unwrap();
    let sh = Arc::new(state::Shared::new(
        stages.clone(),
        Arc::new(LogObserver(Arc::clone(&stages.0))),
        lock,
    ));
    let a = put(&sh, "A", Phase::Preparing);
    let token = sh.lock().jobs[&a].token.clone();

    worker::download_one(&sh, a, &meta("A"), &token);

    let log = stages.0.log.lock().unwrap().clone();
    let at = |line: &str| log.iter().position(|l| l == line);
    let downloaded = at("downloaded A").expect("the download completed");
    let dropped = at("dropped A").expect("its package was dropped");
    let finished = at(&format!("job {} finished cancelled", a.0)).expect("A finished");
    assert!(downloaded < dropped && dropped < finished, "{log:?}");
    assert!(
        sh.lock().installs.is_empty(),
        "never queued for the installer"
    );
}

#[test]
fn a_finished_download_waits_for_the_installer() {
    let stages = FakeStages::new(u64::MAX);
    let events = Arc::new(Events::default());
    let sh = Arc::new(shared(&stages, events.clone()));
    let a = put(&sh, "A", Phase::Preparing);

    worker::download_one(&sh, a, &meta("A"), &CancelToken::new());

    let st = sh.lock();
    assert_eq!(st.jobs[&a].phase, Phase::Downloaded);
    assert!(matches!(&st.installs[0], (id, Ready::Install(p)) if *id == a && p.title == "A"));
    assert_eq!(events.of(a), ["downloaded"]);
}

#[test]
fn batch_results_follow_submission_order() {
    let (a, c) = (JobId::next(), JobId::next());
    let results = batch_results(
        vec![
            Ok(a),
            Err(ManagerError::AlreadyQueued {
                region: "B".into(),
                package_type: "ortho".into(),
            }),
            Ok(c),
        ],
        vec![
            JobOutcome::Installed(install_result("A")),
            JobOutcome::Failed(ManagerError::DownloadFailed {
                url: "C".into(),
                reason: "connection reset".into(),
            }),
        ],
    );

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].as_ref().unwrap().region, "A");
    assert!(matches!(
        results[1],
        Err(ManagerError::AlreadyQueued { .. })
    ));
    assert!(matches!(
        results[2],
        Err(ManagerError::DownloadFailed { .. })
    ));

    let cancelled = batch_results(vec![Ok(a)], vec![JobOutcome::Cancelled]);
    assert!(matches!(cancelled[0], Err(ManagerError::Cancelled)));
}

#[test]
fn outcomes_are_handed_over_once() {
    let stages = FakeStages::new(0);
    let sh = shared(&stages, Arc::default());
    let a = put(&sh, "A", Phase::Downloading);
    {
        let mut st = sh.lock();
        sh.finish(&mut st, a, JobOutcome::Cancelled);
    }

    let first = sh.lock().take_finished();
    assert!(matches!(first.get(&a), Some(JobOutcome::Cancelled)));
    assert!(sh.lock().take_finished().is_empty());
}

#[test]
fn waiting_for_finished_jobs_claims_their_outcomes_in_order() {
    let stages = FakeStages::new(u64::MAX);
    let queue = idle_queue(&stages, Arc::default());
    let a = put(&queue.shared, "A", Phase::Downloading);
    {
        let mut st = queue.shared.lock();
        queue.shared.finish(&mut st, a, JobOutcome::Removed);
    }

    let ids = [JobId(u64::MAX), a];
    // Checked first, so a wrong answer fails here instead of blocking in
    // `wait_for`.
    assert!(
        !queue.shared.lock().still_waiting_for(&ids),
        "every id is finished or unknown"
    );

    let outcomes = queue.wait_for(&ids);

    assert!(matches!(
        outcomes[..],
        [JobOutcome::Cancelled, JobOutcome::Removed]
    ));
    assert!(matches!(queue.wait_for(&[a])[0], JobOutcome::Cancelled));
}

#[test]
fn a_panicking_stage_fails_with_its_name() {
    let failed: ManagerResult<()> = worker::guarded("install", || panic!("install blew up for A"));
    assert!(
        matches!(&failed, Err(ManagerError::Panicked { stage: "install", message })
            if message.contains("blew up")),
        "{failed:?}"
    );

    assert_eq!(worker::guarded("install", || Ok(7)).unwrap(), 7);
}

#[test]
fn an_install_that_panics_or_never_ends_its_swap_leaves_swapping_off() {
    let stages = FakeStages::new(u64::MAX);
    stages.0.skip_end_swap.lock().unwrap().insert("A".into());
    stages
        .0
        .panic_in
        .lock()
        .unwrap()
        .insert("B".into(), "install");
    let events = Arc::new(Events::default());
    let sh = shared(&stages, events.clone());

    let a = put(&sh, "A", Phase::Installing);
    worker::install_one(&sh, a, payload(&stages, "A"), CancelToken::new());
    assert!(!sh.lock().swapping);
    assert!(matches!(sh.lock().finished[&a], JobOutcome::Installed(_)));
    assert_eq!(
        events.of(a),
        [
            "installing Extracting",
            "installing Installing",
            "finished installed"
        ]
    );

    let b = put(&sh, "B", Phase::Installing);
    worker::install_one(&sh, b, payload(&stages, "B"), CancelToken::new());
    assert!(!sh.lock().swapping);
    assert!(matches!(
        &sh.lock().finished[&b],
        JobOutcome::Failed(ManagerError::Panicked {
            stage: "install",
            ..
        })
    ));
}

#[test]
fn a_cancelled_downloaded_job_is_finished_without_installing() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    let b = put(&sh, "B", Phase::Installing);
    let token = CancelToken::new();
    token.cancel();

    worker::install_one(&sh, b, payload(&stages, "B"), token);

    assert!(matches!(sh.lock().finished[&b], JobOutcome::Cancelled));
    assert!(!stages.0.logged("swapped B"));
    assert!(!stages.0.logged("installed B"));
}

#[test]
fn a_cancelled_remove_removes_nothing_and_another_removes() {
    let stages = FakeStages::new(u64::MAX);
    let events = Arc::new(Events::default());
    let sh = shared(&stages, events.clone());
    let cancelled = insert(&mut sh.lock(), remove_eu(), Phase::Removing);
    let token = CancelToken::new();
    token.cancel();

    worker::remove_one(&sh, cancelled, token);

    assert!(matches!(
        sh.lock().finished[&cancelled],
        JobOutcome::Cancelled
    ));
    assert!(!stages.0.logged("removed EU"));

    let removal = insert(&mut sh.lock(), remove_eu(), Phase::Removing);
    worker::remove_one(&sh, removal, CancelToken::new());
    assert!(matches!(sh.lock().finished[&removal], JobOutcome::Removed));
    assert!(stages.0.logged("removed EU"));
    assert_eq!(events.of(removal), ["removing", "finished removed"]);
}

#[test]
fn an_observer_that_panics_is_contained() {
    let stages = FakeStages::new(0);
    let lock = lock::QueueLock::acquire(stages.temp_dir()).unwrap();
    let sh = state::Shared::new(stages.clone(), Arc::new(PanickingObserver), lock);
    let a = put(&sh, "A", Phase::Downloading);

    sh.emit(a, JobEvent::Downloaded);
    {
        let mut st = sh.lock();
        sh.finish(&mut st, a, JobOutcome::Cancelled);
    }

    assert!(matches!(sh.lock().finished[&a], JobOutcome::Cancelled));
}

#[test]
fn queued_jobs_finish_at_once() {
    let stages = FakeStages::new(u64::MAX);
    let events = Arc::new(Events::default());
    let sh = shared(&stages, events.clone());
    let a = put(&sh, "A", Phase::Queued);
    let removal = insert(&mut sh.lock(), remove_eu(), Phase::Queued);

    assert_eq!(sh.cancel(a), CancelResult::Cancelled);
    assert_eq!(sh.cancel(removal), CancelResult::Cancelled);

    let st = sh.lock();
    assert!(st.downloads.is_empty() && st.installs.is_empty());
    assert!(st.jobs.is_empty());
    assert_eq!(events.of(a), ["finished cancelled"]);
    assert_eq!(events.of(removal), ["finished cancelled"]);
    assert!(!stages.0.logged("prepared A"));
}

#[test]
fn held_jobs_have_their_token_raised() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    for phase in [
        Phase::Preparing,
        Phase::WaitingForSpace,
        Phase::Downloading,
        Phase::Installing,
    ] {
        let id = put(&sh, "A", phase);

        assert_eq!(sh.cancel(id), CancelResult::Cancelled);

        let st = sh.lock();
        assert!(st.jobs[&id].token.is_cancelled(), "{phase:?}");
        assert_eq!(st.jobs[&id].phase, phase, "its thread finishes it");
    }
}

#[test]
fn a_downloaded_job_finishes_only_after_its_payload_is_dropped() {
    let stages = FakeStages::new(u64::MAX);
    // An open gate: dropping the payload logs, and passes at once.
    Fake::hold(&stages.0.hold_drop, "C").open();
    let lock = lock::QueueLock::acquire(stages.temp_dir()).unwrap();
    let sh = state::Shared::new(
        stages.clone(),
        Arc::new(LogObserver(Arc::clone(&stages.0))),
        lock,
    );
    let c = put_downloaded(&sh, &stages, "C");

    assert_eq!(sh.cancel(c), CancelResult::Cancelled);

    let log = stages.0.log.lock().unwrap().clone();
    let at = |line: &str| log.iter().position(|l| l == line);
    let dropped = at("dropped C").expect("the payload was dropped");
    let finished = at(&format!("job {} finished cancelled", c.0)).expect("C finished");
    assert!(dropped < finished, "{log:?}");
    assert!(sh.lock().installs.is_empty());
}

#[test]
fn swaps_and_removes_are_too_late() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    let swap = put(&sh, "D", Phase::Swapping);
    let removal = insert(&mut sh.lock(), remove_eu(), Phase::Removing);

    assert_eq!(sh.cancel(swap), CancelResult::TooLate);
    assert_eq!(sh.cancel(removal), CancelResult::TooLate);

    let st = sh.lock();
    assert!(!st.jobs[&swap].token.is_cancelled());
    assert!(!st.jobs[&removal].token.is_cancelled());
}

#[test]
fn an_unknown_or_cancelling_job() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    let cancelling = put(&sh, "C", Phase::Cancelling);

    assert_eq!(sh.cancel(JobId(u64::MAX)), CancelResult::Unknown);
    assert_eq!(sh.cancel(cancelling), CancelResult::Cancelled);
    assert!(
        sh.lock().jobs.contains_key(&cancelling),
        "its canceller finishes it"
    );
}

#[test]
fn a_cancelled_install_may_not_begin_its_swap() {
    let mut st = State::<Payload>::new();
    let a = insert(&mut st, install("A"), Phase::Installing);

    assert!(!st.begin_swap(a, true));
    assert!(!st.swapping);
    assert_eq!(st.jobs[&a].phase, Phase::Installing);

    assert!(st.begin_swap(a, false));
    assert!(st.swapping);
    assert_eq!(st.jobs[&a].phase, Phase::Swapping);
}

#[test]
fn cancel_all_takes_every_phase_and_defers_downloaded_jobs() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    let queued = put(&sh, "A", Phase::Queued);
    let running = put(&sh, "B", Phase::Downloading);
    let downloaded = put_downloaded(&sh, &stages, "C");
    let swapping = put(&sh, "D", Phase::Swapping);

    let mut st = sh.lock();
    let taken = sh.cancel_every_locked(&mut st, false);

    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].id, downloaded);
    assert!(taken[0].finish_after);
    assert_eq!(st.jobs[&downloaded].phase, Phase::Cancelling);
    assert!(matches!(st.finished[&queued], JobOutcome::Cancelled));
    assert!(st.jobs[&running].token.is_cancelled());
    assert!(!st.jobs[&swapping].token.is_cancelled());
    assert!(!st.abandoned);
    drop(st);
    drop(taken);
}

#[test]
fn cancel_all_finishes_a_downloaded_job_once_its_payload_is_dropped() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    let downloaded = put_downloaded(&sh, &stages, "C");

    sh.cancel_every(false);

    let st = sh.lock();
    assert!(matches!(st.finished[&downloaded], JobOutcome::Cancelled));
    assert!(st.jobs.is_empty() && st.installs.is_empty());
}

#[test]
fn abandon_finishes_downloaded_jobs_at_once() {
    let stages = FakeStages::new(u64::MAX);
    let sh = shared(&stages, Arc::default());
    let downloaded = put_downloaded(&sh, &stages, "C");

    let mut st = sh.lock();
    let taken = sh.cancel_every_locked(&mut st, true);

    assert_eq!(taken.len(), 1);
    assert!(!taken[0].finish_after);
    assert!(st.abandoned);
    assert!(matches!(st.finished[&downloaded], JobOutcome::Cancelled));
    drop(st);
    drop(taken);
}

#[test]
fn waiters_wait_for_unfinished_jobs_unless_abandoned_and_not_swapping() {
    let mut st = State::<Payload>::new();
    let a = insert(&mut st, install("A"), Phase::Downloading);

    assert!(st.still_waiting_for(&[a]));
    assert!(!st.still_waiting_for(&[JobId(u64::MAX)]));
    assert!(st.still_busy());

    st.abandoned = true;
    st.swapping = true;
    assert!(st.still_waiting_for(&[a]), "a running swap is waited for");
    assert!(st.still_busy());

    st.swapping = false;
    assert!(!st.still_waiting_for(&[a]));
    assert!(!st.still_busy());

    assert!(!State::<Payload>::new().still_busy());
}
