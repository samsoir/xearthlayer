//! Types for the fuse3 filesystem implementation.

use fuse3::raw::MountHandle as Fuse3MountHandle;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use thiserror::Error;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// Result type for fuse3 operations.
pub type Fuse3Result<T> = Result<T, Fuse3Error>;

/// Errors that can occur in the fuse3 filesystem.
#[derive(Debug, Error)]
pub enum Fuse3Error {
    /// I/O error during filesystem operations
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// Mount operation failed
    #[error("Mount failed: {0}")]
    MountFailed(String),

    /// Invalid path
    #[error("Invalid path: {0}")]
    InvalidPath(String),
}

/// Handle to a mounted fuse3 filesystem.
///
/// When dropped, the filesystem is automatically unmounted.
/// This is a wrapper around fuse3's MountHandle that provides
/// a cleaner API for XEarthLayer.
///
/// The handle can be awaited - it will resolve when the filesystem
/// is unmounted (e.g., via Ctrl+C or `fusermount -u`).
pub struct MountHandle {
    inner: Fuse3MountHandle,
}

impl MountHandle {
    /// Create a new mount handle from a fuse3 mount handle.
    pub(crate) fn new(inner: Fuse3MountHandle) -> Self {
        Self { inner }
    }

    /// Unmount the filesystem.
    ///
    /// This is called automatically when the handle is dropped,
    /// but can be called explicitly for more control.
    pub async fn unmount(self) -> io::Result<()> {
        self.inner.unmount().await
    }
}

/// Implement Future so the handle can be awaited.
/// Resolves when the filesystem is unmounted.
impl Future for MountHandle {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Delegate to the inner MountHandle's Future implementation
        Pin::new(&mut self.inner).poll(cx)
    }
}

/// Handle to a spawned fuse3 filesystem task.
///
/// This wraps a `JoinHandle` for the fuse3 mount task, allowing the mount
/// to run in the background while providing control over unmounting.
///
/// Unlike `MountHandle`, this can be safely stored and dropped outside
/// of an async context because the actual fuse3 handle is managed by
/// the spawned task.
pub struct SpawnedMountHandle {
    /// The spawned task handle
    task: Option<JoinHandle<io::Result<()>>>,
    /// Channel to signal unmount
    unmount_tx: Option<oneshot::Sender<()>>,
    /// Mountpoint for fallback unmount via fusermount
    mountpoint: PathBuf,
}

impl SpawnedMountHandle {
    /// Create a new spawned mount handle.
    pub(crate) fn new(
        task: JoinHandle<io::Result<()>>,
        unmount_tx: oneshot::Sender<()>,
        mountpoint: PathBuf,
    ) -> Self {
        Self {
            task: Some(task),
            unmount_tx: Some(unmount_tx),
            mountpoint,
        }
    }

    /// A handle with no task, only the unmount signal: dropping it sends the
    /// signal and waits for nothing, and no unmount command runs.
    #[cfg(test)]
    pub(crate) fn signal_only(unmount_tx: oneshot::Sender<()>, mountpoint: PathBuf) -> Self {
        Self {
            task: None,
            unmount_tx: Some(unmount_tx),
            mountpoint,
        }
    }

    /// Create a `SpawnedMountHandle` from a fuse3 `MountHandle`.
    ///
    /// Spawns a tokio task that runs the FUSE event loop and handles
    /// unmount signals cleanly by calling `handle.unmount().await`
    /// instead of just dropping the handle.
    ///
    /// This is the shared implementation for all three FUSE filesystem
    /// types (OrthoUnionFS, PassthroughFS, UnionFS).
    pub(crate) fn spawn_from_handle(handle: Fuse3MountHandle, mountpoint: PathBuf) -> Self {
        let (unmount_tx, unmount_rx) = oneshot::channel::<()>();

        let task = tokio::spawn(Self::mount_task(handle, unmount_rx));

        Self::new(task, unmount_tx, mountpoint)
    }

    /// The async task that runs the FUSE event loop and handles unmount.
    ///
    /// Uses `poll_fn` to poll the handle without taking ownership, so
    /// `handle.unmount()` can be called explicitly when the unmount
    /// signal arrives. This ensures fuse3 cleanly disconnects from
    /// the kernel and drains pending operations (including `release()`
    /// calls for open file handles).
    pub(crate) async fn mount_task<F>(
        handle: F,
        unmount_rx: oneshot::Receiver<()>,
    ) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>> + Unpin,
    {
        let mut handle = handle;
        tokio::select! {
            result = std::future::poll_fn(|cx| Pin::new(&mut handle).poll(cx)) => result,
            _ = unmount_rx => {
                // Unmount signal received — the handle is still owned because
                // poll_fn only borrowed it. Drop it to trigger fuse3's internal
                // unmount (MountHandle::drop → spawn inner_unmount).
                drop(handle);
                Ok(())
            },
        }
    }

    /// Unmount the filesystem asynchronously.
    ///
    /// Signals the mount task to unmount and waits for it to complete.
    pub async fn unmount(mut self) -> io::Result<()> {
        // Signal the task to unmount
        if let Some(tx) = self.unmount_tx.take() {
            let _ = tx.send(());
        }

        // Wait for the task to complete
        if let Some(task) = self.task.take() {
            match task.await {
                Ok(result) => result,
                Err(e) => Err(io::Error::other(format!("Mount task panicked: {}", e))),
            }
        } else {
            Ok(())
        }
    }

    /// Unmount the filesystem synchronously using fusermount.
    ///
    /// This is a fallback for when we can't use async unmount.
    /// Uses escalating unmount strategy:
    /// 1. Signal task to unmount gracefully
    /// 2. Try `fusermount -u` (graceful unmount)
    /// 3. If busy, try `fusermount -uz` (lazy unmount)
    pub fn unmount_sync(&mut self) {
        let mountpoint_str = self.mountpoint.to_string_lossy().to_string();

        self.signal_unmount();

        // Wait for the task to complete the unmount. The fuse3 MountHandle::drop()
        // spawns an internal tokio task for unmount — we must keep our task alive
        // long enough for that to finish. Poll with short sleeps up to a timeout.
        if let Some(task) = self.task.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

            let mut finished = false;
            while std::time::Instant::now() < deadline {
                if task.is_finished() {
                    debug!(mountpoint = %mountpoint_str, "Mount task completed");
                    finished = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }

            if !finished {
                // Task didn't finish in time — abort and fall back to umount.
                warn!(
                    mountpoint = %mountpoint_str,
                    "Mount task did not complete within 5s, aborting"
                );
                task.abort();
            }
        }

        // Always verify the mount is actually gone. The fuse3 task completing
        // does NOT prove the kernel released the mount — on macFUSE it routinely
        // leaves the mount wedged — so we must check and force-unmount rather
        // than trust task completion. `is_mounted` is platform-correct, so a
        // false here genuinely means unmounted.
        if !Self::is_mounted(&self.mountpoint) {
            debug!(mountpoint = %mountpoint_str, "Unmounted cleanly");
            return;
        }

        debug!(mountpoint = %mountpoint_str, "Still mounted, forcing unmount");

        let graceful_success = Self::try_unmount(&mountpoint_str, false);

        if graceful_success {
            debug!(mountpoint = %mountpoint_str, "Graceful unmount succeeded");
        } else {
            std::thread::sleep(std::time::Duration::from_millis(500));

            if Self::is_mounted(&self.mountpoint) {
                warn!(
                    mountpoint = %mountpoint_str,
                    "Graceful unmount failed (likely busy), escalating to lazy unmount"
                );

                let lazy_success = Self::try_unmount(&mountpoint_str, true);

                if lazy_success {
                    debug!(mountpoint = %mountpoint_str, "Lazy unmount succeeded");
                } else {
                    warn!(
                        mountpoint = %mountpoint_str,
                        "Lazy unmount also failed - mount may require manual cleanup"
                    );
                }
            }
        }
    }

    /// Signal the task to stop, if the signal is still unsent. Returns
    /// whether it was sent now.
    ///
    /// The mount_task will drop the fuse3 MountHandle, triggering its
    /// internal unmount which drains pending kernel operations (release()
    /// calls for open file handles, etc.).
    fn signal_unmount(&mut self) -> bool {
        let Some(tx) = self.unmount_tx.take() else {
            return false;
        };
        debug!(mountpoint = %self.mountpoint.display(), "Sending unmount signal");
        let _ = tx.send(());
        true
    }

    /// Attempt to unmount the filesystem at `mountpoint`.
    ///
    /// Delegates to the platform-abstracted [`unmount_fuse`] helper
    /// (fusermount on Linux, umount on macOS).
    ///
    /// # Arguments
    /// * `mountpoint` - Path to unmount
    /// * `lazy` - If true, escalate to the platform's most aggressive unmount
    ///   (Linux lazy `-uz`, macOS force `-f`)
    ///
    /// # Returns
    /// `true` if unmount command succeeded, `false` otherwise
    fn try_unmount(mountpoint: &str, lazy: bool) -> bool {
        crate::system::unmount_fuse(std::path::Path::new(mountpoint), lazy)
    }

    /// Check if a path is currently mounted.
    ///
    /// Delegates to the shared, platform-aware [`crate::system::is_path_mounted`]
    /// so mount detection lives in exactly one place. A wrong answer here is not
    /// cosmetic: `unmount_sync` only escalates to a real `umount` when this
    /// returns `true`.
    fn is_mounted(path: &Path) -> bool {
        crate::system::is_path_mounted(path)
    }
}

impl Drop for SpawnedMountHandle {
    fn drop(&mut self) {
        // If we're being dropped without explicit unmount, try fusermount
        if self.task.is_some() {
            self.unmount_sync();
        } else {
            // No task to wait for or mount to check: only a signal still
            // unsent, which only a handle made without a task has.
            self.signal_unmount();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fuse3_error_io() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "file not found");
        let err: Fuse3Error = io_err.into();
        assert!(err.to_string().contains("I/O error"));
    }

    #[test]
    fn test_fuse3_error_mount_failed() {
        let err = Fuse3Error::MountFailed("permission denied".to_string());
        assert!(err.to_string().contains("Mount failed"));
        assert!(err.to_string().contains("permission denied"));
    }

    #[test]
    fn test_fuse3_error_invalid_path() {
        let err = Fuse3Error::InvalidPath("/invalid/path".to_string());
        assert!(err.to_string().contains("Invalid path"));
        assert!(err.to_string().contains("/invalid/path"));
    }

    #[test]
    #[allow(clippy::unnecessary_literal_unwrap)]
    fn test_fuse3_result_type() {
        // Test that Fuse3Result works as expected
        let ok_result: Fuse3Result<i32> = Ok(42);
        assert_eq!(ok_result.unwrap(), 42);

        let err_result: Fuse3Result<i32> = Err(Fuse3Error::InvalidPath("test".to_string()));
        assert!(err_result.is_err());
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn test_spawned_mount_handle_creation() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        rt.block_on(async {
            let (tx, _rx) = oneshot::channel();
            let task = tokio::spawn(async { Ok(()) });
            let mountpoint = PathBuf::from("/test/mount");

            let handle = SpawnedMountHandle::new(task, tx, mountpoint.clone());

            // Handle should have task and channel
            assert!(handle.task.is_some());
            assert!(handle.unmount_tx.is_some());
            assert_eq!(handle.mountpoint, mountpoint);
        });
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn test_spawned_mount_handle_unmount_async() {
        let (tx, rx) = oneshot::channel();

        // Create a task that waits for unmount signal
        let task = tokio::spawn(async move {
            let _ = rx.await;
            Ok(())
        });

        let mountpoint = PathBuf::from("/test/mount");
        let handle = SpawnedMountHandle::new(task, tx, mountpoint);

        // Unmount should complete successfully
        let result = handle.unmount().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn test_spawn_from_mount_handle_unmount_signal_completes() {
        use std::time::Duration;

        // Simulate a MountHandle-like future that runs until cancelled
        let (_stop_tx, stop_rx) = oneshot::channel::<()>();

        // Create a mock "mount handle" future — runs until stop signal
        let mock_handle_future = async move {
            let _ = stop_rx.await;
            Ok::<(), io::Error>(())
        };

        // Use spawn_mount_task directly (the shared logic)
        let (unmount_tx, unmount_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(SpawnedMountHandle::mount_task(
            Box::pin(mock_handle_future),
            unmount_rx,
        ));
        let mountpoint = PathBuf::from("/test/spawn_from_handle");
        let handle = SpawnedMountHandle::new(task, unmount_tx, mountpoint);

        // Unmount should signal and complete cleanly
        let result = tokio::time::timeout(Duration::from_secs(2), handle.unmount()).await;

        assert!(result.is_ok(), "unmount should complete within timeout");
        assert!(result.unwrap().is_ok(), "unmount should succeed");
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn test_spawn_from_mount_handle_natural_exit() {
        use std::time::Duration;

        // Mock handle that exits immediately (simulates external unmount)
        let mock_handle_future = async { Ok::<(), io::Error>(()) };

        let (unmount_tx, unmount_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(SpawnedMountHandle::mount_task(
            Box::pin(mock_handle_future),
            unmount_rx,
        ));
        let mountpoint = PathBuf::from("/test/natural_exit");
        let mut handle = SpawnedMountHandle::new(task, unmount_tx, mountpoint);

        // Task should complete on its own
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Take task to check it completed
        if let Some(task) = handle.task.take() {
            let result = tokio::time::timeout(Duration::from_secs(1), task).await;
            assert!(result.is_ok(), "task should have completed naturally");
        }
        // Prevent Drop from trying unmount_sync
        handle.unmount_tx.take();
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn test_spawned_mount_handle_unmount_task_already_done() {
        let (tx, _rx) = oneshot::channel();

        // Create a task that completes immediately
        let task = tokio::spawn(async { Ok(()) });

        // Wait for task to complete
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let mountpoint = PathBuf::from("/test/mount");
        let mut handle = SpawnedMountHandle::new(task, tx, mountpoint);

        // Take the unmount_tx before calling unmount
        handle.unmount_tx.take();
        handle.task.take();

        // Unmount with no task should succeed
        let result = handle.unmount().await;
        assert!(result.is_ok());
    }

    /// The unmount signal ends the mount task cleanly, whatever the mount is doing.
    #[test]
    fn the_mount_task_ends_cleanly_on_the_unmount_signal() {
        use futures::FutureExt;

        let (tx, rx) = oneshot::channel();
        tx.send(()).unwrap();

        let ended =
            SpawnedMountHandle::mount_task(Box::pin(std::future::pending::<io::Result<()>>()), rx)
                .now_or_never();

        assert!(matches!(ended, Some(Ok(()))));
    }

    /// A mount that ends on its own ends the task with the mount's own result.
    #[test]
    fn the_mount_task_returns_the_mounts_own_end() {
        use futures::FutureExt;

        let (_tx, rx) = oneshot::channel();
        let failed = SpawnedMountHandle::mount_task(
            Box::pin(std::future::ready(Err(io::Error::other("gone")))),
            rx,
        )
        .now_or_never();
        let (_tx, rx) = oneshot::channel();
        let finished =
            SpawnedMountHandle::mount_task(Box::pin(std::future::ready(Ok(()))), rx).now_or_never();

        assert!(matches!(failed, Some(Err(e)) if e.to_string() == "gone"));
        assert!(matches!(finished, Some(Ok(()))));
    }

    /// The unmount signal is sent once, and only while it is still unsent.
    #[test]
    fn the_unmount_signal_is_sent_once() {
        let (tx, mut rx) = oneshot::channel();
        let mut handle = SpawnedMountHandle::signal_only(tx, PathBuf::from("/test/mount"));

        assert!(handle.signal_unmount());
        assert!(rx.try_recv().is_ok());
        assert!(!handle.signal_unmount());
    }

    /// A handle with no task to wait for still signals its unmount when dropped.
    #[test]
    fn dropping_a_handle_with_no_task_signals_its_unmount() {
        let (tx, mut rx) = oneshot::channel();

        drop(SpawnedMountHandle::signal_only(
            tx,
            PathBuf::from("/test/mount"),
        ));

        assert!(rx.try_recv().is_ok());
    }

    /// With no task and no signal left, unmounting has nothing to do and succeeds.
    #[test]
    fn unmount_with_nothing_left_is_ok() {
        use futures::FutureExt;

        let handle = SpawnedMountHandle {
            task: None,
            unmount_tx: None,
            mountpoint: PathBuf::from("/test/mount"),
        };

        assert!(matches!(handle.unmount().now_or_never(), Some(Ok(()))));
    }
}
