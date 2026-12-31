//! Process liveness and the instance lock.

use std::path::Path;

/// The PID recorded in an instance lock file, if it holds one.
///
/// An unreadable or unparseable lock reads as absent: a corrupt lock should be
/// replaced, never treated as a live owner that can never be cleared.
pub fn recorded_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path).ok()?.trim().parse().ok()
}

/// The PID of another live `xearthlayer run` that holds this instance lock.
///
/// Our own PID is not "another instance", and a PID that is no longer alive is
/// a stale lock.
pub fn running_instance(lock_path: &Path) -> Option<u32> {
    running_instance_with(lock_path, std::process::id(), is_alive)
}

/// [`running_instance`] with our own PID and the liveness check given.
pub fn running_instance_with(
    lock_path: &Path,
    own_pid: u32,
    is_alive: impl Fn(u32) -> bool,
) -> Option<u32> {
    recorded_pid(lock_path).filter(|&pid| pid != own_pid && is_alive(pid))
}

/// Is a process with this PID currently running?
///
/// Uses signal 0, which performs the permission and existence checks of
/// `kill(2)` without delivering anything. `EPERM` counts as alive: the process
/// exists, it simply belongs to another user.
///
/// Only meaningful on Unix. Windows is not a target for XEarthLayer, and this
/// returns `false` there rather than pretending to know.
pub fn is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            // Signal 0 to PID 0 addresses the caller's whole process group,
            // which is never the question being asked here.
            return false;
        }
        // A PID no process can have. Cast, it would turn negative and address
        // every process we may signal, or a process group.
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: kill() with signal 0 sends nothing. It only reports whether
        // the PID exists and whether we may signal it.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_process_is_alive() {
        assert!(is_alive(std::process::id()));
    }

    #[test]
    fn pid_zero_is_never_reported_alive() {
        // PID 0 means "my process group" to kill(2), so answering from the
        // syscall would be answering a different question.
        assert!(!is_alive(0));
    }

    #[test]
    fn a_pid_beyond_pid_t_is_never_reported_alive() {
        // Cast to pid_t these are negative: -1 addresses every process we
        // may signal, and other negatives address a process group.
        assert!(!is_alive(u32::MAX));
        assert!(!is_alive(i32::MAX as u32 + 1));
    }

    #[cfg(unix)]
    #[test]
    fn the_parent_process_is_alive() {
        // A live process that is not us, and stays alive while the test runs.
        // The dead-PID direction is deliberately not asserted: a recycled PID
        // would make it flaky. That logic is covered where the predicate is
        // injected (`running_instance_with`, and the running-instance preflight check).
        assert!(is_alive(std::os::unix::process::parent_id()));
    }

    fn lock_with(contents: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("xearthlayer.lock");
        std::fs::write(&path, contents).expect("write lock");
        (dir, path)
    }

    #[test]
    fn recorded_pid_reads_a_pid_with_whitespace() {
        let (_dir, path) = lock_with("4242\n");
        assert_eq!(recorded_pid(&path), Some(4242));
    }

    #[test]
    fn recorded_pid_is_none_for_a_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(recorded_pid(&dir.path().join("absent.lock")), None);
    }

    #[test]
    fn recorded_pid_is_none_for_garbage() {
        let (_dir, path) = lock_with("not a pid");
        assert_eq!(recorded_pid(&path), None);
    }

    #[test]
    fn our_own_pid_is_not_another_instance() {
        let (_dir, path) = lock_with(&std::process::id().to_string());
        assert_eq!(running_instance(&path), None);
    }

    #[test]
    fn a_pid_no_process_can_have_is_not_a_running_instance() {
        // A reaped child's PID could be recycled; one beyond pid_t never is.
        let (_dir, path) = lock_with("4294967295");
        assert_eq!(running_instance(&path), None);
    }

    #[test]
    fn a_live_pid_other_than_ours_is_a_running_instance() {
        let (_dir, path) = lock_with("4242");
        assert_eq!(running_instance_with(&path, 1, |_| true), Some(4242));
        assert_eq!(running_instance_with(&path, 4242, |_| true), None);
        assert_eq!(running_instance_with(&path, 1, |_| false), None);
    }

    #[test]
    fn the_liveness_check_is_asked_about_the_recorded_pid() {
        let (_dir, path) = lock_with("4242");
        assert_eq!(
            running_instance_with(&path, 1, |pid| pid == 4242),
            Some(4242)
        );
        assert_eq!(running_instance_with(&path, 1, |pid| pid == 4243), None);
    }
}
