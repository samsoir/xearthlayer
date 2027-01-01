//! Platform-abstracted FUSE mount-table operations.
//!
//! Linux unmounts FUSE filesystems with `fusermount3`/`fusermount` and exposes
//! the mount table as `/proc/mounts`, while macOS (macFUSE) uses the BSD
//! `umount(8)` and `mount(8)`. Everything that needs to unmount a mount or ask
//! "is this path mounted?" shares the same platform logic, so it lives here
//! once: the spawned-mount Drop fallback (which also serves a panic on the
//! main thread, #418), stale-mount recovery, and the package manager's status
//! display.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use tracing::{debug, warn};

/// Unmount the FUSE filesystem at `mountpoint`.
///
/// `force` requests the most aggressive unmount the platform offers — Linux's
/// lazy `-uz` (detach now, clean up when idle) or macOS's `-f` (force). It is
/// used as an escalation when a graceful unmount fails because the mount is
/// still busy.
///
/// Returns `true` if the mountpoint ended up unmounted, including the benign
/// case where it was already not mounted.
pub fn unmount_fuse(mountpoint: &Path, force: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        // macFUSE unmounts via BSD umount(8). This helper is only reached as a
        // fallback from the Drop path and stale-mount recovery, where the daemon
        // may be wedged and we just want the mount gone — so we always force
        // (`-f`) to detach immediately rather than risk blocking. The normal,
        // clean teardown goes through the async `MountHandle::unmount`, not
        // this path; `force` is therefore advisory on macOS.
        let _ = force;
        run_unmount(Command::new("umount").arg("-f").arg(mountpoint), mountpoint)
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Nothing mounted there: already the outcome we want. Asked of the
        // kernel's table, not of fusermount, whose answer for a plain
        // directory depends on who runs it (as root it skips its mtab check
        // and the kernel refuses), and which may not be installed at all.
        let mounts = std::fs::read_to_string("/proc/mounts").ok();
        if !needs_unmount(mounts.as_deref(), &mountpoint.to_string_lossy()) {
            return true;
        }
        let flag = if force { "-uz" } else { "-u" };
        // Prefer fusermount3 (libfuse3), fall back to fusermount (libfuse2).
        let mut cmd = Command::new("fusermount3");
        cmd.arg(flag).arg(mountpoint);
        if run_unmount(&mut cmd, mountpoint) {
            return true;
        }
        let mut fallback = Command::new("fusermount");
        fallback.arg(flag).arg(mountpoint);
        run_unmount(&mut fallback, mountpoint)
    }
}

/// Whether `path` is currently a mountpoint, per the OS mount table.
///
/// Platform-specific because the mount table lives in different places: Linux
/// exposes it as `/proc/mounts`; macOS has no such file and must be queried via
/// `mount(8)`. A wrong answer here is not cosmetic — callers gate real `umount`
/// escalation (`SpawnedMountHandle`) and the user-facing package mount status on
/// it, so a Linux-only implementation silently mis-reports every macOS mount.
///
/// This answers "is the kernel mount-table entry present", which is also `true`
/// for a wedged macFUSE mount (daemon dead, entry lingering) — exactly the
/// zombie the unmount fallback must still act on. Use [`is_stale_fuse_mount`] to
/// distinguish a healthy mount from a wedged one.
pub fn is_path_mounted(path: &Path) -> bool {
    let path_str = path.to_string_lossy();

    #[cfg(target_os = "macos")]
    {
        macos_mount_table().is_some_and(|table| mount_output_contains(&table, &path_str))
    }

    #[cfg(not(target_os = "macos"))]
    {
        match std::fs::read_to_string("/proc/mounts") {
            Ok(mounts) => proc_mounts_contains(&mounts, &path_str),
            Err(_) => false,
        }
    }
}

/// Whether Linux must run an unmount for `path`, given the content of
/// `/proc/mounts` (`None`: it could not be read). A path the table does not
/// list is already unmounted; an unreadable table means trying anyway.
#[cfg(not(target_os = "macos"))]
fn needs_unmount(mounts: Option<&str>, path: &str) -> bool {
    mounts.is_none_or(|m| proc_mounts_contains(m, path))
}

/// Whether `/proc/mounts` content lists `path` as a mountpoint.
///
/// Pure function (no I/O) so the parsing is unit-testable. Each line is
/// `device mountpoint fstype opts ...`; we match field 2, after decoding the
/// kernel's octal escapes (a space is written `\040`).
#[cfg(not(target_os = "macos"))]
fn proc_mounts_contains(mounts: &str, path: &str) -> bool {
    mounts.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next(); // device
        fields
            .next()
            .is_some_and(|field| unescape_mount_field(field) == path.as_bytes())
    })
}

/// A `/proc/mounts` field with each `\ooo` (three octal digits) decoded to
/// its byte; anything else is kept as written.
#[cfg(not(target_os = "macos"))]
fn unescape_mount_field(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes
            .get(i + 1..i + 4)
            .filter(|d| bytes[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match octal {
            Some(d) => {
                let value = d.iter().fold(0u32, |v, c| v * 8 + u32::from(c - b'0'));
                out.push(value as u8);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    out
}

/// Whether BSD `mount(8)` output lists `path` as a mountpoint.
///
/// Pure function (no I/O) so the parsing is unit-testable. Lines look like
/// `device on /mount/point (fstype, opts...)`; the mountpoint sits between
/// " on " and the trailing " (". Splitting on the last " (" keeps mountpoints
/// that contain spaces (e.g. `X-Plane 12`) intact.
#[cfg(target_os = "macos")]
fn mount_output_contains(output: &str, path: &str) -> bool {
    output
        .lines()
        .filter_map(bsd_mount_line)
        .any(|(mountpoint, _)| mountpoint == path)
}

/// The mount point and the flags of one BSD `mount(8)` line,
/// `device on /mount/point (fstype, flag, ...)`. The first flag is the
/// filesystem type.
fn bsd_mount_line(line: &str) -> Option<(&str, Vec<&str>)> {
    let (_, rest) = line.split_once(" on ")?;
    let (mountpoint, flags) = rest.rsplit_once(" (")?;
    Some((
        mountpoint,
        flags.trim_end_matches(')').split(", ").collect(),
    ))
}

/// A macFUSE volume in the macOS mount table (#362).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacfuseMount {
    /// The mount point, as the mount table names it.
    pub path: String,
    /// Whether the volume carries the `fskit` flag, which every volume
    /// XEarthLayer mounts should: macOS mounts through macFUSE's FSKit
    /// backend only, so a macFUSE volume without it was mounted by
    /// something else.
    pub fskit: bool,
}

/// Every macFUSE volume in BSD `mount(8)` output, in table order. An FSKit
/// volume carries the `fskit` flag (macFUSE 5.5.0, macOS 26.6):
///   macfuse://<UUID> on <dir> (macfuse, nodev, nosuid, noowners, noatime,
///   fskit, mounted by <user>)
///
/// Pure and compiled on every platform, so the parsing is tested on Linux
/// too.
pub fn macfuse_mounts_in(output: &str) -> Vec<MacfuseMount> {
    output
        .lines()
        .filter_map(bsd_mount_line)
        .filter(|(_, flags)| flags.first() == Some(&"macfuse"))
        .map(|(mountpoint, flags)| MacfuseMount {
            path: mountpoint.to_string(),
            fskit: flags.contains(&"fskit"),
        })
        .collect()
}

/// The macFUSE volume mounted on `path`, from BSD `mount(8)` output; `None`
/// when no macFUSE volume is mounted there.
pub fn macfuse_mount_in(output: &str, path: &str) -> Option<MacfuseMount> {
    macfuse_mounts_in(output)
        .into_iter()
        .find(|mount| mount.path == path)
}

/// The mount table as `mount(8)` prints it; macOS only, `None` elsewhere.
pub fn macos_mount_table() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let output = Command::new("/sbin/mount").output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// How often [`wait_for_macfuse_mount`] reads the mount table.
const MOUNT_TABLE_POLL: Duration = Duration::from_millis(25);

/// The macFUSE volume mounted on `mountpoint`, waiting up to `deadline` for
/// macOS to list it: fuse3 can return from a mount before the volume is in
/// the mount table (#349). `None` on other platforms, or when no macFUSE
/// volume appears there in time.
pub fn wait_for_macfuse_mount(mountpoint: &Path, deadline: Duration) -> Option<MacfuseMount> {
    wait_for_macfuse_mount_with(mountpoint, deadline, macos_mount_table, std::thread::sleep)
}

/// [`wait_for_macfuse_mount`] with the mount table and the pause between reads given.
///
/// `read_table` answers the table as `mount(8)` prints it; `sleep` is called
/// with [`MOUNT_TABLE_POLL`] between reads. The deadline is still the real clock's.
pub fn wait_for_macfuse_mount_with(
    mountpoint: &Path,
    deadline: Duration,
    mut read_table: impl FnMut() -> Option<String>,
    mut sleep: impl FnMut(Duration),
) -> Option<MacfuseMount> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // The table names the resolved path (`/private/var`, not `/var`).
    let path = mountpoint.canonicalize().ok()?;
    let path = path.to_string_lossy();
    let give_up = Instant::now() + deadline;
    loop {
        let found = read_table().and_then(|table| macfuse_mount_in(&table, &path));
        if found.is_some() || Instant::now() >= give_up {
            return found;
        }
        sleep(MOUNT_TABLE_POLL);
    }
}

/// Detect a stale FUSE mount at `mountpoint`.
///
/// A FUSE mount whose daemon died without unmounting (crash, SIGKILL,
/// system sleep) stays in the kernel mount table, but every operation on
/// it fails — on macOS/macFUSE with `ENXIO` ("Device not configured"),
/// on Linux with `ENOTCONN` ("Transport endpoint is not connected").
/// Mounting over such a corpse fails, so it must be cleared first.
///
/// A healthy mount, an ordinary directory, or a missing path are all
/// reported as not stale.
///
/// Detection uses `opendir(2)` (via `read_dir`), not `stat(2)`: on macOS
/// the kernel serves cached attributes for a dead macFUSE mountpoint, so
/// `stat` succeeds while any real operation — including reading the
/// directory — fails with `ENXIO` (verified empirically against a killed
/// mount).
pub fn is_stale_fuse_mount(mountpoint: &Path) -> bool {
    match std::fs::read_dir(mountpoint) {
        Ok(_) => false,
        Err(e) => is_stale_mount_error(&e),
    }
}

/// Classify an I/O error from `stat(2)` on a mountpoint as "stale FUSE
/// mount" or not. Extracted as a pure function for testability.
fn is_stale_mount_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENXIO) | Some(libc::ENOTCONN)
    )
}

/// Detect and clear a stale FUSE mount at `mountpoint`.
///
/// Returns `true` if a stale mount was found and successfully unmounted,
/// `false` if the mountpoint was healthy (nothing to do). Logs a warning
/// if a stale mount is found but cannot be cleared.
pub fn recover_stale_fuse_mount(mountpoint: &Path) -> bool {
    if !is_stale_fuse_mount(mountpoint) {
        return false;
    }
    warn!(
        mountpoint = %mountpoint.display(),
        "Stale FUSE mount detected from a previous run; force-unmounting"
    );
    let cleared = unmount_fuse(mountpoint, true);
    if !cleared {
        warn!(
            mountpoint = %mountpoint.display(),
            "Could not clear stale FUSE mount; mounting will likely fail. \
             Unmount manually with: umount <mountpoint>"
        );
    }
    cleared
}

/// Run one unmount command, treating "already unmounted" as success.
fn run_unmount(cmd: &mut Command, mountpoint: &Path) -> bool {
    match cmd.output() {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // An already-detached mount is the outcome we want, so a "not
            // mounted"/"not currently mounted" error still counts as success.
            if stderr.contains("not mounted")
                || stderr.contains("not currently mounted")
                || stderr.contains("not found")
            {
                true
            } else {
                debug!(
                    mountpoint = %mountpoint.display(),
                    stderr = %stderr,
                    "unmount command failed"
                );
                false
            }
        }
        Err(e) => {
            warn!(
                mountpoint = %mountpoint.display(),
                error = %e,
                "failed to run unmount command"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unmounting a path that isn't a mountpoint must be treated as success
    /// (the desired end state — nothing mounted there — already holds), as
    /// root or not, with or without fusermount installed. On macOS this also
    /// exercises the real `umount(8)` and its stderr parsing; on Linux the
    /// `/proc/mounts` check answers first. Needs no live FUSE mount, so it is
    /// safe in CI.
    #[test]
    fn unmount_of_non_mountpoint_reports_success() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            unmount_fuse(dir.path(), false),
            "non-mountpoint should be reported as already unmounted"
        );
    }

    /// Linux asks `/proc/mounts` before running `fusermount`: a path it does
    /// not list is already unmounted, whoever asks (as root, fusermount3
    /// skips its mtab check and the kernel answers EPERM or EINVAL instead of
    /// "not found"). A listed path, including a dead mount, is still
    /// unmounted; an unreadable table falls back to trying.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_unmounts_only_what_proc_mounts_lists() {
        let mounts = "/dev/nvme0n1p2 / ext4 rw 0 0\n";
        assert!(!needs_unmount(Some(mounts), "/tmp/not-a-mount"));
        assert!(needs_unmount(
            Some("xel /mnt/ortho fuse rw 0 0\n"),
            "/mnt/ortho"
        ));
        assert!(!needs_unmount(Some(""), "/mnt/ortho"));
        assert!(needs_unmount(None, "/mnt/ortho"));
    }

    /// `/proc/mounts` writes a space in a mountpoint as `\040` (and a tab,
    /// newline and backslash as `\011`, `\012`, `\134`); X-Plane's own
    /// folder is `X-Plane 12`, so a mount under it must still be found.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn proc_mounts_octal_escapes_are_decoded() {
        let mounts = "xearthlayer /home/u/X-Plane\\04012/Custom\\040Scenery/zOrtho fuse.xearthlayer rw 0 0\n";
        let path = "/home/u/X-Plane 12/Custom Scenery/zOrtho";
        assert!(proc_mounts_contains(mounts, path));
        assert!(needs_unmount(Some(mounts), path));
        assert!(proc_mounts_contains(
            "d /a\\134b\\011c fuse rw 0 0\n",
            "/a\\b\tc"
        ));
        assert!(!proc_mounts_contains(mounts, "/home/u/X-Plane"));
    }

    /// The stale-mount errno classification: ENXIO (macFUSE) and ENOTCONN
    /// (Linux FUSE) mean a dead mount; anything else does not. A real dead
    /// mount cannot be created in CI, so the policy is tested via the pure
    /// classifier.
    #[test]
    fn stale_mount_error_classification() {
        let stale_macos = std::io::Error::from_raw_os_error(libc::ENXIO);
        let stale_linux = std::io::Error::from_raw_os_error(libc::ENOTCONN);
        let missing = std::io::Error::from_raw_os_error(libc::ENOENT);
        let denied = std::io::Error::from_raw_os_error(libc::EACCES);

        assert!(is_stale_mount_error(&stale_macos), "ENXIO is stale");
        assert!(is_stale_mount_error(&stale_linux), "ENOTCONN is stale");
        assert!(!is_stale_mount_error(&missing), "ENOENT is not stale");
        assert!(!is_stale_mount_error(&denied), "EACCES is not stale");
    }

    /// A healthy directory is not a stale mount.
    #[test]
    fn healthy_directory_is_not_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_stale_fuse_mount(dir.path()));
    }

    /// A missing path is not a stale mount (nothing to recover).
    #[test]
    fn missing_path_is_not_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist");
        assert!(!is_stale_fuse_mount(&missing));
    }

    /// Recovery on a healthy mountpoint is a no-op that reports false.
    #[test]
    fn recover_on_healthy_mountpoint_is_noop() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!recover_stale_fuse_mount(dir.path()));
    }

    /// A freshly created directory is not a mountpoint. Exercises the real
    /// platform mount-table query end to end without needing a live mount.
    #[test]
    fn ordinary_directory_is_not_mounted() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_path_mounted(dir.path()));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn proc_mounts_contains_detects_mountpoint() {
        let mounts = "proc /proc proc rw,nosuid 0 0\n\
                      fuse.xel /mnt/zzXEL_ortho fuse rw 0 0\n\
                      /dev/sda1 / ext4 rw 0 0\n";
        assert!(proc_mounts_contains(mounts, "/mnt/zzXEL_ortho"));
        assert!(proc_mounts_contains(mounts, "/"));
        assert!(!proc_mounts_contains(mounts, "/mnt/not_mounted"));
    }

    /// `mount(8)` on macOS 26.6 with macFUSE 5.5.0: XEarthLayer's FSKit
    /// volume (whose mount point has a space), a macFUSE volume without the
    /// `fskit` flag, and others.
    const MACOS_MOUNT_TABLE: &str = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
macfuse://8F0C2D51-6E57-4E7A-9B0F-3A2D1C4B5E6F on /Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho (macfuse, nodev, nosuid, noowners, noatime, fskit, mounted by me)
vault@macfuse0 on /Volumes/Vault (macfuse, nodev, nosuid, synchronous, mounted by me)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)
";

    #[test]
    fn macfuse_mount_in_reads_fskit_from_the_mount_flags() {
        assert_eq!(
            macfuse_mount_in(
                MACOS_MOUNT_TABLE,
                "/Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho"
            ),
            Some(MacfuseMount {
                path: "/Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho".to_string(),
                fskit: true,
            })
        );
    }

    #[test]
    fn macfuse_mount_in_reports_a_volume_without_the_fskit_flag() {
        assert_eq!(
            macfuse_mount_in(MACOS_MOUNT_TABLE, "/Volumes/Vault").map(|mount| mount.fskit),
            Some(false)
        );
    }

    #[test]
    fn macfuse_mount_in_ignores_paths_that_are_not_macfuse_volumes() {
        assert_eq!(macfuse_mount_in(MACOS_MOUNT_TABLE, "/"), None);
        assert_eq!(
            macfuse_mount_in(MACOS_MOUNT_TABLE, "/System/Volumes/Data/home"),
            None
        );
        assert_eq!(macfuse_mount_in(MACOS_MOUNT_TABLE, "/Users/me"), None);
        assert_eq!(macfuse_mount_in("", "/"), None);
    }

    #[test]
    fn macfuse_mount_in_does_not_take_fskit_from_a_mount_point_name() {
        let table = "x@macfuse0 on /Volumes/fskit, scratch (macfuse, nodev, mounted by me)\n";
        assert_eq!(
            macfuse_mount_in(table, "/Volumes/fskit, scratch").map(|mount| mount.fskit),
            Some(false)
        );
    }

    #[test]
    fn macfuse_mounts_in_lists_every_macfuse_volume_in_table_order() {
        let paths: Vec<String> = macfuse_mounts_in(MACOS_MOUNT_TABLE)
            .into_iter()
            .map(|mount| mount.path)
            .collect();
        assert_eq!(
            paths,
            vec![
                "/Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho".to_string(),
                "/Volumes/Vault".to_string(),
            ]
        );
    }

    /// Off macOS there is no macFUSE mount table, so the wait answers at once:
    /// it reads no table and never waits.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn wait_for_macfuse_mount_answers_none_at_once_off_macos() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            wait_for_macfuse_mount_with(
                dir.path(),
                Duration::from_secs(5),
                || panic!("read the table"),
                |_| panic!("waited"),
            ),
            None
        );
        assert_eq!(macos_mount_table(), None);
    }

    /// On macOS the wait reads the table again after each sleep until the volume is listed.
    #[cfg(target_os = "macos")]
    #[test]
    fn wait_for_macfuse_mount_reads_again_until_the_volume_is_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().canonicalize().unwrap();
        let listed = format!(
            "xearthlayer@macfuse0 on {} (macfuse, nodev, nosuid, synchronous, mounted by me)\n",
            path.display()
        );
        let mut reads = 0;
        let mut sleeps = 0;
        let found = wait_for_macfuse_mount_with(
            dir.path(),
            Duration::from_secs(5),
            || {
                reads += 1;
                Some(if reads < 3 {
                    "/dev/disk1s1 on / (apfs, local, journaled)\n".to_string()
                } else {
                    listed.clone()
                })
            },
            |_| sleeps += 1,
        );
        assert!(found.is_some());
        assert_eq!((reads, sleeps), (3, 2));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mount_output_contains_detects_macfuse_mountpoint() {
        // Real macFUSE line shape, including a mountpoint that contains spaces.
        let output = "/dev/disk1s1 on / (apfs, local, journaled)\n\
                      xearthlayer@macfuse0 on /Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho (macfuse, nodev, nosuid, synchronous, mounted by me)\n";
        assert!(mount_output_contains(
            output,
            "/Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho"
        ));
        assert!(mount_output_contains(output, "/"));
        assert!(!mount_output_contains(output, "/Users/me/elsewhere"));
    }
}
