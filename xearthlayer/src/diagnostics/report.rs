//! System diagnostics report and info collectors.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A comprehensive system diagnostics report.
#[derive(Debug, Clone)]
pub struct SystemReport {
    /// XEarthLayer version
    pub xearthlayer_version: String,
    /// Operating system information
    pub os: OsInfo,
    /// Hardware information
    pub hardware: HardwareInfo,
    /// GPU information
    pub gpu: GpuInfo,
    /// Disk space information
    pub disk: DiskInfo,
    /// Network information
    pub network: NetworkInfo,
    /// XEarthLayer configuration (with secrets redacted)
    pub config: ConfigInfo,
    /// macFUSE installation and XEarthLayer's volume (macOS only)
    pub macfuse: Option<MacfuseInfo>,
}

/// Operating system information.
#[derive(Debug, Clone, Default)]
pub struct OsInfo {
    pub kernel: Option<String>,
    pub os_name: Option<String>,
    pub desktop: Option<String>,
    pub display_server: Option<String>,
}

/// Hardware information.
#[derive(Debug, Clone, Default)]
pub struct HardwareInfo {
    pub cpu_model: Option<String>,
    pub cpu_cores: Option<u32>,
    pub memory_gb: Option<f64>,
}

/// GPU information.
#[derive(Debug, Clone, Default)]
pub struct GpuInfo {
    pub gpus: Vec<String>,
    pub vram_mb: Option<u64>,
    pub vram_source: Option<String>,
    /// The wgpu adapters the `gpu-detect` preflight check found (#475):
    /// the report lists them and never enumerates.
    pub adapters: Vec<crate::system::GpuAdapter>,
}

/// Disk space information.
///
/// Reports both the root filesystem (annotated when running on an
/// ostree-based atomic distro where 100% rootfs is the steady state)
/// and the writable paths XEarthLayer actually uses (cache directory,
/// package install location). See issue #188 for context.
#[derive(Debug, Clone, Default)]
pub struct DiskInfo {
    /// Root filesystem total size as displayed by `df -h /`.
    pub root_total: Option<String>,
    /// Root filesystem used as displayed by `df -h /`.
    pub root_used: Option<String>,
    /// Root filesystem use% as displayed by `df -h /`.
    pub root_percent: Option<String>,
    /// True if the host appears to be an ostree-based atomic distro
    /// where the rootfs is intentionally sized to its content.
    pub is_immutable_os: bool,
    /// Resolved cache directory path (`cache.directory` from config).
    pub cache_dir_path: Option<String>,
    /// Disk usage of the cache directory (e.g. "12.3G"), via `du -sh`.
    pub cache_dir_size: Option<String>,
    /// Bytes available on the filesystem holding the cache directory.
    pub cache_dir_available: Option<String>,
    /// Resolved package install location (`packages.install_location`
    /// from config, or [`crate::paths::packages_dir`] when unset).
    pub install_location_path: Option<String>,
    /// Bytes available on the filesystem holding the install location.
    pub install_location_available: Option<String>,
    /// Whether [`crate::paths::config_dir`] exists.
    pub config_exists: bool,
}

/// Network information.
#[derive(Debug, Clone, Default)]
pub struct NetworkInfo {
    pub default_interface: Option<String>,
}

/// macFUSE (#362): the installed version, whether the `MFMount` framework
/// the FSKit mount loads is present and, while `xearthlayer run` is up, the
/// macFUSE volume serving its ortho mount. The volume is read from the mount
/// table, because diagnostics runs in its own process and cannot ask the
/// service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacfuseInfo {
    /// Whether macFUSE's filesystem bundle is installed.
    pub installed: bool,
    /// The installed version, when its `Info.plist` could be read.
    pub version: Option<String>,
    /// Whether `MFMount.framework` is present (macFUSE 5.3.3 or later).
    pub mfmount: bool,
    /// Each macFUSE volume mounted on an ortho mount folder.
    pub volumes: Vec<crate::system::MacfuseMount>,
}

impl MacfuseInfo {
    fn collect() -> Self {
        Self::from_parts(
            Path::new(crate::system::MACFUSE_BUNDLE).exists(),
            crate::system::installed_macfuse_version(),
            Path::new(crate::system::MACFUSE_MFMOUNT).exists(),
            &crate::system::macos_mount_table().unwrap_or_default(),
        )
    }

    /// From what was found on disk and `mount(8)` output, keeping only the
    /// macFUSE volumes mounted on an ortho mount folder.
    fn from_parts(
        installed: bool,
        version: Option<String>,
        mfmount: bool,
        mount_table: &str,
    ) -> Self {
        let volumes = crate::system::macfuse_mounts_in(mount_table)
            .into_iter()
            .filter(|mount| {
                Path::new(&mount.path).file_name()
                    == Some(crate::manager::ORTHO_MOUNT_FOLDER.as_ref())
            })
            .collect();
        Self {
            installed,
            version,
            mfmount,
            volumes,
        }
    }
}

impl fmt::Display for MacfuseInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "## macFUSE")?;
        match (self.installed, &self.version) {
            (false, _) => writeln!(f, "Version: not installed")?,
            (true, Some(version)) => writeln!(f, "Version: {}", version)?,
            (true, None) => writeln!(f, "Version: unknown (Info.plist unreadable)")?,
        }
        writeln!(
            f,
            "MFMount framework: {}",
            if self.mfmount { "yes" } else { "no" }
        )?;
        if self.volumes.is_empty() {
            writeln!(
                f,
                "Mounted: no XEarthLayer volume (is xearthlayer run running?)"
            )?;
        }
        for volume in &self.volumes {
            if volume.fskit {
                writeln!(f, "Mounted: FSKit, {}", volume.path)?;
            } else {
                writeln!(
                    f,
                    "Mounted: {}, not served by FSKit (no fskit flag in the mount table)",
                    volume.path
                )?;
            }
        }
        writeln!(f)
    }
}

/// XEarthLayer configuration (secrets redacted).
#[derive(Debug, Clone, Default)]
pub struct ConfigInfo {
    pub config_path: Option<String>,
    pub config_contents: Option<String>,
}

impl SystemReport {
    /// Collect system diagnostics. `gpu_adapters` are the GPUs the
    /// `gpu-detect` preflight check detected (#475): collecting a report
    /// never enumerates them again.
    pub fn collect(gpu_adapters: Vec<crate::system::GpuAdapter>) -> Self {
        Self {
            xearthlayer_version: crate::VERSION.to_string(),
            os: OsInfo::collect(),
            hardware: HardwareInfo::collect(),
            gpu: GpuInfo {
                adapters: gpu_adapters,
                ..GpuInfo::collect()
            },
            disk: DiskInfo::collect(),
            network: NetworkInfo::collect(),
            config: ConfigInfo::collect(),
            macfuse: cfg!(target_os = "macos").then(MacfuseInfo::collect),
        }
    }
}

/// Run a command and return its trimmed stdout, or `None` on failure / empty.
///
/// Used by the macOS collectors, which read hardware/OS facts from `sysctl`,
/// `sw_vers`, and `route` rather than the Linux `/proc` and `/etc` files.
#[cfg(target_os = "macos")]
fn command_output(cmd: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(cmd).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Extract the interface name from `route -n get default` output.
///
/// Pure function (no I/O) so the parsing is unit-testable. The relevant line
/// looks like `  interface: en0`.
#[cfg(target_os = "macos")]
fn parse_default_interface(route_output: &str) -> Option<String> {
    route_output.lines().find_map(|line| {
        line.split_once(':')
            .filter(|(key, _)| key.trim() == "interface")
            .map(|(_, value)| value.trim().to_string())
    })
}

impl OsInfo {
    fn collect() -> Self {
        let mut info = Self::default();

        // Kernel version
        if let Ok(output) = Command::new("uname").arg("-r").output() {
            if output.status.success() {
                info.kernel = Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
            }
        }

        // OS Release
        if let Ok(content) = fs::read_to_string("/etc/os-release") {
            for line in content.lines() {
                if line.starts_with("PRETTY_NAME=") {
                    info.os_name = Some(
                        line.trim_start_matches("PRETTY_NAME=")
                            .trim_matches('"')
                            .to_string(),
                    );
                    break;
                }
            }
        }

        // macOS has no /etc/os-release; assemble the name from sw_vers.
        #[cfg(target_os = "macos")]
        if info.os_name.is_none() {
            if let (Some(name), Some(version)) = (
                command_output("sw_vers", &["-productName"]),
                command_output("sw_vers", &["-productVersion"]),
            ) {
                info.os_name = Some(format!("{} {}", name, version));
            }
        }

        // Desktop environment
        if let Ok(desktop) = std::env::var("XDG_CURRENT_DESKTOP") {
            info.desktop = Some(desktop);
        } else if let Ok(desktop) = std::env::var("DESKTOP_SESSION") {
            info.desktop = Some(desktop);
        }

        // Display server
        if let Ok(display) = std::env::var("XDG_SESSION_TYPE") {
            info.display_server = Some(display);
        }

        info
    }
}

impl HardwareInfo {
    fn collect() -> Self {
        let mut info = Self::default();

        // macOS has no /proc; read CPU/memory facts from sysctl.
        #[cfg(target_os = "macos")]
        {
            info.cpu_model = command_output("sysctl", &["-n", "machdep.cpu.brand_string"]);
            info.cpu_cores =
                command_output("sysctl", &["-n", "hw.logicalcpu"]).and_then(|s| s.parse().ok());
            info.memory_gb = command_output("sysctl", &["-n", "hw.memsize"])
                .and_then(|s| s.parse::<u64>().ok())
                .map(|bytes| bytes as f64 / 1024.0 / 1024.0 / 1024.0);
        }

        // CPU info
        if let Ok(content) = fs::read_to_string("/proc/cpuinfo") {
            let mut cpu_count = 0;

            for line in content.lines() {
                if line.starts_with("model name") && info.cpu_model.is_none() {
                    if let Some(name) = line.split(':').nth(1) {
                        info.cpu_model = Some(name.trim().to_string());
                    }
                }
                if line.starts_with("processor") {
                    cpu_count += 1;
                }
            }

            if cpu_count > 0 {
                info.cpu_cores = Some(cpu_count);
            }
        }

        // Memory info
        if let Ok(content) = fs::read_to_string("/proc/meminfo") {
            for line in content.lines() {
                if line.starts_with("MemTotal:") {
                    if let Some(mem_str) = line.split_whitespace().nth(1) {
                        if let Ok(mem_kb) = mem_str.parse::<u64>() {
                            info.memory_gb = Some(mem_kb as f64 / 1024.0 / 1024.0);
                        }
                    }
                    break;
                }
            }
        }

        info
    }
}

impl GpuInfo {
    fn collect() -> Self {
        let mut info = Self::default();

        // Try lspci for GPU info
        if let Ok(output) = Command::new("lspci").output() {
            if output.status.success() {
                let lspci = String::from_utf8_lossy(&output.stdout);
                for line in lspci.lines() {
                    if line.contains("VGA") || line.contains("3D controller") {
                        if let Some(idx) = line.find(": ") {
                            info.gpus.push(line[idx + 2..].to_string());
                        }
                    }
                }
            }
        }

        // Try NVIDIA VRAM
        if let Ok(output) = Command::new("nvidia-smi")
            .args(["--query-gpu=memory.total", "--format=csv,noheader,nounits"])
            .output()
        {
            if output.status.success() {
                let vram = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if let Ok(mb) = vram.parse::<u64>() {
                    info.vram_mb = Some(mb);
                    info.vram_source = Some("NVIDIA".to_string());
                }
            }
        }

        // Try AMD VRAM
        if info.vram_mb.is_none() {
            if let Ok(paths) = glob::glob("/sys/class/drm/card*/device/mem_info_vram_total") {
                for path in paths.flatten() {
                    if let Ok(content) = fs::read_to_string(&path) {
                        if let Ok(bytes) = content.trim().parse::<u64>() {
                            info.vram_mb = Some(bytes / 1024 / 1024);
                            info.vram_source = Some("AMD".to_string());
                            break;
                        }
                    }
                }
            }
        }

        info
    }
}

impl DiskInfo {
    /// Collect disk info from the user's environment, loading config from
    /// the default path. Falls back to default config if loading fails.
    fn collect() -> Self {
        let config = crate::config::ConfigFile::load().unwrap_or_default();
        Self::from_config(&config)
    }

    /// Collect disk info using the provided config. The cache directory
    /// and package install location are read from the config (with the
    /// install location falling back to [`crate::paths::packages_dir`]
    /// when unset, matching the rest of the CLI).
    fn from_config(config: &crate::config::ConfigFile) -> Self {
        let mut info = Self::default();

        // Root filesystem (raw; annotation handled by Display).
        if let Ok(output) = Command::new("df").args(["-h", "/"]).output() {
            if output.status.success() {
                let df = String::from_utf8_lossy(&output.stdout);
                for line in df.lines().skip(1) {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 5 {
                        info.root_total = Some(parts[1].to_string());
                        info.root_used = Some(parts[2].to_string());
                        info.root_percent = Some(parts[4].to_string());
                    }
                }
            }
        }

        info.is_immutable_os = crate::system::is_immutable_os();

        // Cache directory: read from config (already tilde-expanded by parser).
        let cache_dir = &config.cache.directory;
        info.cache_dir_path = Some(cache_dir.display().to_string());
        if cache_dir.exists() {
            let mut du = Command::new("du");
            du.args(["-sh", &cache_dir.to_string_lossy()]);
            // The directory exists, so a missing size means `du` did not finish
            // in time (or failed) - not that there is nothing there. Say so
            // rather than letting it read as "(not created)".
            info.cache_dir_size = Some(
                run_bounded(du, COMMAND_TIMEOUT)
                    .and_then(|out| out.split_whitespace().next().map(str::to_string))
                    .unwrap_or_else(|| UNMEASURED_SIZE.to_string()),
            );
        }
        if let Ok(fs) = crate::system::fs_info(cache_dir_for_statvfs(cache_dir)) {
            info.cache_dir_available =
                Some(crate::config::format_size(fs.available_bytes as usize));
        }

        // Package install location: same priority as the CLI
        // (config value > paths::packages_dir()).
        let install_location = config
            .packages
            .install_location
            .clone()
            .unwrap_or_else(default_install_location);
        info.install_location_path = Some(install_location.display().to_string());
        if let Ok(fs) = crate::system::fs_info(cache_dir_for_statvfs(&install_location)) {
            info.install_location_available =
                Some(crate::config::format_size(fs.available_bytes as usize));
        }

        // Config directory existence (independent of cache/install paths).
        let config_dir = crate::paths::config_dir();
        info.config_exists = config_dir.exists();

        info
    }
}

/// Walk up the path until we find an ancestor that exists, so `statvfs`
/// can succeed even when the cache or install directory hasn't been
/// created yet (fresh installs hit this on first diagnostics run).
fn cache_dir_for_statvfs(path: &Path) -> &Path {
    let mut current = path;
    loop {
        if current.exists() {
            return current;
        }
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent,
            _ => return Path::new("/"),
        }
    }
}

/// Default package install location when `packages.install_location`
/// is unset, mirroring the priority used by the packages CLI subcommands.
fn default_install_location() -> PathBuf {
    crate::paths::packages_dir()
}

impl NetworkInfo {
    fn collect() -> Self {
        let mut info = Self::default();

        if let Ok(output) = Command::new("ip")
            .args(["route", "show", "default"])
            .output()
        {
            if output.status.success() {
                let route = String::from_utf8_lossy(&output.stdout);
                if let Some(line) = route.lines().next() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if let Some(idx) = parts.iter().position(|&x| x == "dev") {
                        if let Some(iface) = parts.get(idx + 1) {
                            info.default_interface = Some(iface.to_string());
                        }
                    }
                }
            }
        }

        // macOS has no `ip`; ask the BSD routing table for the default route.
        #[cfg(target_os = "macos")]
        if info.default_interface.is_none() {
            if let Some(out) = command_output("route", &["-n", "get", "default"]) {
                info.default_interface = parse_default_interface(&out);
            }
        }

        info
    }
}

impl ConfigInfo {
    /// Report the configuration file that is actually in use, as resolved by
    /// [`crate::paths::config_file`].
    fn collect() -> Self {
        Self::from_path(&crate::paths::config_file())
    }

    /// Read `config_path`, redacting secrets. Absent file means empty report.
    fn from_path(config_path: &Path) -> Self {
        let mut info = Self::default();

        if config_path.exists() {
            info.config_path = Some(config_path.display().to_string());

            if let Ok(content) = fs::read_to_string(config_path) {
                info.config_contents = Some(redact_sensitive_ini(&content));
            }
        }

        info
    }
}

/// Track the current INI section while walking lines so we can construct
/// `section.key` names and look them up via [`ConfigKey`].
fn parse_section_header(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
        Some(&trimmed[1..trimmed.len() - 1])
    } else {
        None
    }
}

/// Shown in place of the cache size when `du` did not finish within
/// [`COMMAND_TIMEOUT`]. The directory exists in that case, so reporting it as
/// missing would be wrong.
const UNMEASURED_SIZE: &str = "size unmeasured";

/// Upper bound for an external command run by the diagnostics report.
///
/// Every collector here is meant to be O(1), but `du` walks the cache tree and
/// grows with its contents: on a multi-terabyte cache it can run for minutes or
/// longer. `xearthlayer diagnostics` is what the bug report template asks users
/// to paste, so it has to finish even when the number it wants is expensive.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// How often to check whether a bounded child has exited.
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Runs `cmd` and returns its stdout, or `None` if it fails or outlives
/// `timeout`.
///
/// On timeout the child is killed and reaped, so a slow command costs the
/// caller `timeout` rather than however long the command would have taken.
/// `None` means "no value to report" for every failure mode — the collectors
/// here all treat a missing field as a normal outcome.
///
/// # Output must fit the pipe buffer
///
/// stdout is piped but not drained until the child exits, so a command that
/// writes more than the pipe holds (64 KiB on Linux) blocks on the write and
/// never exits. That is not a hang — the deadline still fires and the child is
/// still killed — but the call always costs the full `timeout` and always
/// returns `None`, which reads like a slow command rather than a full pipe.
///
/// Every current caller reports a single line. Draining concurrently would
/// lift the restriction and is the right change if a chatty command ever needs
/// this; until one does, the reader thread it costs is not worth carrying.
fn run_bounded(mut cmd: Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + timeout;
    loop {
        let wait = child.try_wait().map(|exited| exited.map(|s| s.success()));
        match bounded_step(wait, Instant::now(), deadline) {
            BoundedStep::Read => {
                let output = child.wait_with_output().ok()?;
                return Some(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            BoundedStep::Fail => return None,
            BoundedStep::Kill => {
                // Best effort: if the kill or reap fails the child is
                // already gone, which is the outcome we wanted anyway.
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            BoundedStep::Sleep => std::thread::sleep(COMMAND_POLL_INTERVAL),
        }
    }
}

/// What [`run_bounded`] does after one look at its child.
#[derive(Debug, PartialEq, Eq)]
enum BoundedStep {
    /// Exited successfully: read its output.
    Read,
    /// Exited with failure, or could not be waited on: no output.
    Fail,
    /// Still running at the deadline: kill it.
    Kill,
    /// Still running, time left: look again after a pause.
    Sleep,
}

/// One turn of `run_bounded`'s poll. `wait` is `try_wait`'s answer, `Some(success)` once exited.
fn bounded_step(
    wait: std::io::Result<Option<bool>>,
    now: Instant,
    deadline: Instant,
) -> BoundedStep {
    match wait {
        Ok(Some(true)) => BoundedStep::Read,
        Ok(Some(false)) | Err(_) => BoundedStep::Fail,
        Ok(None) if now >= deadline => BoundedStep::Kill,
        Ok(None) => BoundedStep::Sleep,
    }
}

/// Redact sensitive credential values from raw INI text by checking each
/// `key = value` line against [`ConfigKey::is_sensitive`] and substituting
/// [`SENSITIVE_VALUE_MASK`] for the value.
///
/// Section headers, comments, blank lines, non-sensitive entries, and
/// entries with empty values are preserved verbatim — empty values aren't
/// secrets and the absence is informative when reading a diagnostics
/// dump. See issue #162 for why we drive both this and `config list`
/// from the same `is_sensitive` predicate.
fn redact_sensitive_ini(content: &str) -> String {
    use crate::config::{ConfigKey, SENSITIVE_VALUE_MASK};

    let mut out = String::with_capacity(content.len());
    let mut current_section: Option<String> = None;

    for line in content.lines() {
        if let Some(section) = parse_section_header(line) {
            current_section = Some(section.to_string());
            out.push_str(line);
            out.push('\n');
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        let Some(eq_idx) = line.find('=') else {
            out.push_str(line);
            out.push('\n');
            continue;
        };

        let key_part = line[..eq_idx].trim();
        let value_part = line[eq_idx + 1..].trim();
        let qualified = match &current_section {
            Some(s) => format!("{}.{}", s, key_part),
            None => key_part.to_string(),
        };

        let is_sensitive = qualified
            .parse::<ConfigKey>()
            .map(|k| k.is_sensitive())
            .unwrap_or(false);

        if is_sensitive && !value_part.is_empty() {
            out.push_str(&format!("{} = {}\n", key_part, SENSITIVE_VALUE_MASK));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }

    out
}

impl fmt::Display for SystemReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "XEarthLayer Diagnostics")?;
        writeln!(f, "=======================")?;
        writeln!(f)?;
        writeln!(f, "XEarthLayer Version: {}", self.xearthlayer_version)?;
        writeln!(f)?;

        // OS
        writeln!(f, "## Operating System")?;
        if let Some(ref kernel) = self.os.kernel {
            writeln!(f, "Kernel: {}", kernel)?;
        }
        if let Some(ref os_name) = self.os.os_name {
            writeln!(f, "OS: {}", os_name)?;
        }
        if let Some(ref desktop) = self.os.desktop {
            writeln!(f, "Desktop: {}", desktop)?;
        }
        if let Some(ref display) = self.os.display_server {
            writeln!(f, "Display Server: {}", display)?;
        }
        writeln!(f)?;

        // Hardware
        writeln!(f, "## Hardware")?;
        if let (Some(ref model), Some(cores)) = (&self.hardware.cpu_model, self.hardware.cpu_cores)
        {
            writeln!(f, "CPU: {} ({} cores)", model, cores)?;
        }
        if let Some(mem) = self.hardware.memory_gb {
            writeln!(f, "Memory: {:.1} GB", mem)?;
        }
        writeln!(f)?;

        // GPU
        writeln!(f, "## GPU")?;
        for gpu in &self.gpu.gpus {
            writeln!(f, "GPU: {}", gpu)?;
        }
        if let (Some(vram), Some(ref source)) = (self.gpu.vram_mb, &self.gpu.vram_source) {
            writeln!(
                f,
                "VRAM ({}): {} MB ({:.1} GB)",
                source,
                vram,
                vram as f64 / 1024.0
            )?;
        }
        writeln!(f)?;

        // GPU Compute Adapters (wgpu): the ones the gpu-detect preflight
        // check found, which the setup wizard and the service read too
        // (#475). Displaying a report never enumerates.
        {
            writeln!(f, "## GPU Compute Adapters")?;
            let adapters = &self.gpu.adapters;
            if adapters.is_empty() {
                writeln!(f, "  (none found)")?;
            } else {
                for (i, adapter) in adapters.iter().enumerate() {
                    writeln!(f, "  [{}] {}", i, adapter)?;
                }
            }
            writeln!(f)?;
        }

        // Disk
        writeln!(f, "## Disk Space")?;

        // Cache directory: writable path XEL actually uses, comes first
        // so users see the relevant signal at the top.
        if let Some(ref path) = self.disk.cache_dir_path {
            // `du` reports a bare size ("1.5T"); the timeout marker is already
            // a full phrase. Only the former needs the " used" suffix.
            let used = match self.disk.cache_dir_size.as_deref() {
                Some(UNMEASURED_SIZE) => UNMEASURED_SIZE.to_string(),
                Some(size) => format!("{} used", size),
                None => "(not created)".to_string(),
            };
            let avail = self
                .disk
                .cache_dir_available
                .as_deref()
                .unwrap_or("unknown");
            writeln!(
                f,
                "Cache directory: {} ({}, {} available)",
                path, used, avail
            )?;
        }

        if let Some(ref path) = self.disk.install_location_path {
            let avail = self
                .disk
                .install_location_available
                .as_deref()
                .unwrap_or("unknown");
            writeln!(f, "Packages location: {} ({} available)", path, avail)?;
        }

        // Root filesystem: annotated when the host is an atomic distro
        // because 100% rootfs is the steady state, not a problem.
        if let (Some(ref used), Some(ref total), Some(ref percent)) = (
            &self.disk.root_used,
            &self.disk.root_total,
            &self.disk.root_percent,
        ) {
            if self.disk.is_immutable_os {
                writeln!(
                    f,
                    "Root filesystem: {} used of {} ({}) — normal on atomic distro",
                    used, total, percent
                )?;
            } else {
                writeln!(
                    f,
                    "Root filesystem: {} used of {} ({})",
                    used, total, percent
                )?;
            }
        }

        writeln!(
            f,
            "Config directory: {}",
            if self.disk.config_exists {
                "exists"
            } else {
                "(not created)"
            }
        )?;
        writeln!(f)?;

        if let Some(ref macfuse) = self.macfuse {
            write!(f, "{}", macfuse)?;
        }

        // Network
        writeln!(f, "## Network")?;
        if let Some(ref iface) = self.network.default_interface {
            writeln!(f, "Default interface: {}", iface)?;
        }
        writeln!(f)?;

        // Config
        writeln!(f, "## XEarthLayer Configuration")?;
        if let Some(ref path) = self.config.config_path {
            writeln!(f, "Config file: {}", path)?;
            if let Some(ref contents) = self.config.config_contents {
                writeln!(f)?;
                writeln!(f, "```ini")?;
                write!(f, "{}", contents)?;
                writeln!(f, "```")?;
            }
        } else {
            writeln!(f, "Config file: (not created - run 'xearthlayer init')")?;
        }
        writeln!(f)?;

        writeln!(f, "---")?;
        writeln!(f, "Copy the above output into your GitHub issue.")?;

        Ok(())
    }
}

#[cfg(test)]
mod macfuse_tests {
    use super::*;
    use crate::system::MacfuseMount;

    const TABLE: &str = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
macfuse://8F0C2D51 on /Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho (macfuse, nodev, nosuid, noowners, noatime, fskit, mounted by me)
vault@macfuse0 on /Volumes/Vault (macfuse, nodev, nosuid, synchronous, mounted by me)
";

    const ORTHO: &str = "/Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho";

    fn installed(table: &str) -> MacfuseInfo {
        MacfuseInfo::from_parts(true, Some("5.5.0".to_string()), true, table)
    }

    #[test]
    fn only_the_ortho_volume_is_reported() {
        assert_eq!(
            installed(TABLE).volumes,
            vec![MacfuseMount {
                path: ORTHO.to_string(),
                fskit: true,
            }]
        );
    }

    #[test]
    fn the_section_names_the_version_the_framework_and_the_fskit_volume() {
        assert_eq!(
            installed(TABLE).to_string(),
            "## macFUSE\n\
             Version: 5.5.0\n\
             MFMount framework: yes\n\
             Mounted: FSKit, /Users/me/X-Plane 12/Custom Scenery/zzXEL_ortho\n\n"
        );
    }

    #[test]
    fn the_section_flags_an_ortho_volume_without_fskit() {
        let table = "x@macfuse0 on /Users/me/Custom Scenery/zzXEL_ortho (macfuse, nodev)\n";
        assert_eq!(
            installed(table).to_string(),
            "## macFUSE\n\
             Version: 5.5.0\n\
             MFMount framework: yes\n\
             Mounted: /Users/me/Custom Scenery/zzXEL_ortho, not served by FSKit \
             (no fskit flag in the mount table)\n\n"
        );
    }

    #[test]
    fn the_section_says_when_nothing_is_mounted() {
        assert!(installed("")
            .to_string()
            .ends_with("Mounted: no XEarthLayer volume (is xearthlayer run running?)\n\n"));
    }

    #[test]
    fn the_section_says_when_macfuse_is_not_installed() {
        let text = MacfuseInfo::from_parts(false, None, false, "").to_string();
        assert_eq!(
            text,
            "## macFUSE\n\
             Version: not installed\n\
             MFMount framework: no\n\
             Mounted: no XEarthLayer volume (is xearthlayer run running?)\n\n"
        );
    }

    #[test]
    fn the_section_says_when_the_version_cannot_be_read() {
        let text = MacfuseInfo::from_parts(true, None, true, "").to_string();
        assert!(
            text.contains("Version: unknown (Info.plist unreadable)\n"),
            "{text}"
        );
    }

    #[test]
    fn the_section_is_printed_before_network() {
        let mut report = SystemReport {
            xearthlayer_version: "0.0.0".to_string(),
            os: OsInfo::default(),
            hardware: HardwareInfo::default(),
            gpu: GpuInfo::default(),
            disk: DiskInfo::default(),
            network: NetworkInfo::default(),
            config: ConfigInfo::default(),
            macfuse: None,
        };
        assert!(!report.to_string().contains("## macFUSE"));

        report.macfuse = Some(installed(TABLE));
        let text = report.to_string();
        let macfuse = text.find("## macFUSE").expect("a macFUSE section");
        assert!(macfuse < text.find("## Network").unwrap());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    #[test]
    fn parse_default_interface_extracts_iface() {
        let out = "   route to: default\n  destination: default\n  interface: en0\n        flags: <UP,GATEWAY>\n";
        assert_eq!(parse_default_interface(out).as_deref(), Some("en0"));
    }

    #[test]
    fn parse_default_interface_handles_missing() {
        assert_eq!(parse_default_interface(""), None);
        assert_eq!(parse_default_interface("no interface here\n"), None);
    }

    #[test]
    fn hardware_collect_populates_on_macos() {
        // Exercises the sysctl path end to end; every Mac has a CPU model,
        // logical cores, and RAM, so none of these should be None.
        let info = HardwareInfo::collect();
        assert!(info.cpu_model.is_some(), "cpu_model should be detected");
        assert!(info.cpu_cores.is_some(), "cpu_cores should be detected");
        assert!(info.memory_gb.is_some(), "memory_gb should be detected");
    }

    #[test]
    fn os_collect_populates_name_on_macos() {
        let info = OsInfo::collect();
        assert!(info.os_name.is_some(), "os_name should be set via sw_vers");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigFile;
    use tempfile::TempDir;

    /// Build a ConfigFile pointing cache and install location at the
    /// given temp directory subpaths. Used to test that `from_config`
    /// reads from the config rather than hardcoded paths.
    fn config_with_paths(cache_dir: PathBuf, install_location: PathBuf) -> ConfigFile {
        let mut config = ConfigFile::default();
        config.cache.directory = cache_dir;
        config.packages.install_location = Some(install_location);
        config
    }

    /// Regression (diagnostics reported the pre-0.5.0 file): the report must
    /// read whatever `paths::config_file()` resolves to, not a path built from
    /// the home directory. Reading a stale `~/.xearthlayer/config.ini` makes
    /// every bug report show a configuration that is no longer in use.
    #[test]
    fn config_info_reads_the_file_it_is_given() {
        let temp = TempDir::new().unwrap();
        let base = crate::paths::testing::TestDirectories::rooted_at(temp.path());
        let config_path = crate::paths::config_file_in(&base);
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "[provider]\ntype = apple\n").unwrap();

        let info = ConfigInfo::from_path(&config_path);

        assert_eq!(
            info.config_path.as_deref(),
            Some(config_path.display().to_string().as_str())
        );
        assert!(info
            .config_contents
            .as_deref()
            .unwrap()
            .contains("type = apple"));
    }

    #[test]
    fn config_info_is_empty_when_the_file_does_not_exist() {
        let temp = TempDir::new().unwrap();
        let info = ConfigInfo::from_path(&temp.path().join("absent/config.ini"));

        assert!(info.config_path.is_none());
        assert!(info.config_contents.is_none());
    }

    #[test]
    fn from_config_reports_cache_directory_from_config() {
        let temp = TempDir::new().unwrap();
        let cache_dir = temp.path().join("xel-cache");
        let install = temp.path().join("xel-packages");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&install).unwrap();

        let config = config_with_paths(cache_dir.clone(), install.clone());
        let info = DiskInfo::from_config(&config);

        assert_eq!(
            info.cache_dir_path.as_deref(),
            Some(cache_dir.display().to_string().as_str()),
            "cache_dir_path must reflect config.cache.directory"
        );
        assert_eq!(
            info.install_location_path.as_deref(),
            Some(install.display().to_string().as_str()),
            "install_location_path must reflect config.packages.install_location"
        );
    }

    #[test]
    fn from_config_reports_available_bytes_for_existing_paths() {
        let temp = TempDir::new().unwrap();
        let cache_dir = temp.path().join("cache");
        let install = temp.path().join("packages");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&install).unwrap();

        let config = config_with_paths(cache_dir, install);
        let info = DiskInfo::from_config(&config);

        assert!(
            info.cache_dir_available.is_some(),
            "cache_dir_available must be populated when the path exists"
        );
        assert!(
            info.install_location_available.is_some(),
            "install_location_available must be populated when the path exists"
        );
    }

    #[test]
    fn from_config_handles_nonexistent_cache_dir_via_ancestor_walk() {
        // Cache directory doesn't exist yet (fresh install scenario);
        // statvfs should still succeed by walking up to an existing
        // ancestor (the temp dir itself).
        let temp = TempDir::new().unwrap();
        let nonexistent_cache = temp.path().join("not/yet/created/cache");
        let install = temp.path().to_path_buf();

        let config = config_with_paths(nonexistent_cache.clone(), install);
        let info = DiskInfo::from_config(&config);

        assert_eq!(
            info.cache_dir_path.as_deref(),
            Some(nonexistent_cache.display().to_string().as_str()),
            "path is reported as configured even when not yet created"
        );
        assert!(
            info.cache_dir_available.is_some(),
            "available bytes must still be reported via ancestor-walk"
        );
        // The cache dir doesn't exist, so du-based size is None.
        assert!(
            info.cache_dir_size.is_none(),
            "cache_dir_size should be None when path doesn't exist"
        );
    }

    #[test]
    fn from_config_falls_back_to_default_install_location_when_unset() {
        let mut config = ConfigFile::default();
        config.packages.install_location = None;

        let info = DiskInfo::from_config(&config);

        let expected = default_install_location();
        assert_eq!(
            info.install_location_path.as_deref(),
            Some(expected.display().to_string().as_str()),
            "must fall back to the resolver's packages directory when install_location is unset"
        );
    }

    #[test]
    fn cache_dir_for_statvfs_walks_up_to_existing_ancestor() {
        let temp = TempDir::new().unwrap();
        let nested = temp.path().join("a/b/c/d");
        // None of a/b/c/d exists; ancestor walk should land on temp.path().
        let resolved = cache_dir_for_statvfs(&nested);
        assert!(
            resolved.exists(),
            "resolved path must exist; got {}",
            resolved.display()
        );
    }

    #[test]
    fn redact_sensitive_ini_masks_provider_credentials() {
        let input = "\
[provider]
type = google
google_api_key = AIzaTEST_KEY_NOT_REAL_xxxxxx
mapbox_access_token = pk.eyJ1IjoidGVzdCJ9.fake
";
        let redacted = redact_sensitive_ini(input);
        assert!(redacted.contains("type = google"));
        assert!(redacted.contains("google_api_key = xxxxxxxx"));
        assert!(redacted.contains("mapbox_access_token = xxxxxxxx"));
        assert!(!redacted.contains("AIzaTEST"));
        assert!(!redacted.contains("pk.eyJ1"));
    }

    #[test]
    fn redact_sensitive_ini_preserves_empty_credential_values() {
        // Empty values aren't secrets and the absence is informative
        // when reading a diagnostics dump (e.g., "user hasn't set their
        // Google key yet, that's why google provider isn't working").
        let input = "[provider]\ngoogle_api_key =\n";
        let redacted = redact_sensitive_ini(input);
        assert!(
            redacted.contains("google_api_key ="),
            "empty value must pass through verbatim, got: {:?}",
            redacted
        );
        assert!(!redacted.contains("xxxxxxxx"));
    }

    #[test]
    fn redact_sensitive_ini_preserves_non_credentials_and_structure() {
        let input = "\
# top comment
[cache]
directory = /tmp/cache
memory_size = 512MB

; section comment
[provider]
type = bing
";
        let redacted = redact_sensitive_ini(input);
        // Comments, headers, and non-sensitive values all preserved.
        assert!(redacted.contains("# top comment"));
        assert!(redacted.contains("[cache]"));
        assert!(redacted.contains("directory = /tmp/cache"));
        assert!(redacted.contains("memory_size = 512MB"));
        assert!(redacted.contains("; section comment"));
        assert!(redacted.contains("[provider]"));
        assert!(redacted.contains("type = bing"));
        assert!(!redacted.contains("xxxxxxxx"));
    }

    #[test]
    fn redact_sensitive_ini_passes_through_unknown_keys() {
        // Unknown keys (e.g., from a future XEL version, or user typos)
        // pass through unchanged. The exhaustive `is_sensitive` test in
        // config::keys guarantees we never miss a real sensitive variant.
        let input = "[provider]\nfuture_unknown_key = some_value\n";
        let redacted = redact_sensitive_ini(input);
        assert!(redacted.contains("future_unknown_key = some_value"));
    }

    #[test]
    fn redact_sensitive_ini_only_masks_within_correct_section() {
        // A key literally named `google_api_key` outside `[provider]`
        // would be a parse error in ConfigKey, so passes through. This
        // proves we are NOT falling back to substring matching.
        let input = "\
[cache]
google_api_key = THIS_IS_NOT_A_REAL_KEY_AND_NOT_SENSITIVE
";
        let redacted = redact_sensitive_ini(input);
        assert!(redacted.contains("THIS_IS_NOT_A_REAL_KEY_AND_NOT_SENSITIVE"));
    }

    #[test]
    fn run_bounded_reads_a_command_that_exited_in_time() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        assert_eq!(
            bounded_step(Ok(Some(true)), t0, deadline),
            BoundedStep::Read
        );
        // Exiting at or past the deadline still counts: it exited.
        assert_eq!(
            bounded_step(Ok(Some(true)), deadline + Duration::from_secs(1), deadline),
            BoundedStep::Read
        );
    }

    #[test]
    fn run_bounded_kills_a_command_still_running_at_the_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        assert_eq!(
            bounded_step(Ok(None), deadline, deadline),
            BoundedStep::Kill
        );
        assert_eq!(
            bounded_step(Ok(None), deadline + Duration::from_secs(1), deadline),
            BoundedStep::Kill
        );
        assert_eq!(
            bounded_step(Ok(None), deadline - Duration::from_nanos(1), deadline),
            BoundedStep::Sleep
        );
    }

    #[test]
    fn run_bounded_gives_nothing_for_a_failed_command() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        assert_eq!(
            bounded_step(Ok(Some(false)), t0, deadline),
            BoundedStep::Fail
        );
        let broken = Err(std::io::Error::other("wait failed"));
        assert_eq!(bounded_step(broken, t0, deadline), BoundedStep::Fail);
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn run_bounded_returns_stdout_when_command_finishes_in_time() {
        let mut cmd = Command::new("echo");
        cmd.arg("42");
        let out = run_bounded(cmd, Duration::from_secs(5));
        assert_eq!(out.as_deref().map(str::trim), Some("42"));
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn run_bounded_returns_none_when_command_outlives_the_deadline() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let start = std::time::Instant::now();
        let out = run_bounded(cmd, Duration::from_millis(200));
        assert!(out.is_none(), "expected the deadline to win, got {:?}", out);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "run_bounded blocked for {:?} - it did not kill the child",
            start.elapsed()
        );
    }

    #[test]
    fn run_bounded_returns_none_for_a_command_that_does_not_exist() {
        let cmd = Command::new("xel-no-such-binary-hopefully");
        assert!(run_bounded(cmd, Duration::from_secs(1)).is_none());
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn run_bounded_returns_none_when_the_command_fails() {
        let mut cmd = Command::new("false");
        cmd.arg("");
        assert!(run_bounded(cmd, Duration::from_secs(5)).is_none());
    }

    /// The compute adapters are the ones the `gpu-detect` preflight check
    /// detected (#475): the report lists what it was given, and says so
    /// when that is nothing.
    #[test]
    fn the_compute_adapters_section_lists_the_detected_gpus() {
        let mut report = SystemReport {
            xearthlayer_version: "test".to_string(),
            os: OsInfo::default(),
            hardware: HardwareInfo::default(),
            gpu: GpuInfo {
                adapters: vec![crate::system::GpuAdapter {
                    name: "AMD Radeon 780M".to_string(),
                    kind: crate::system::GpuKind::Integrated,
                    backend: "vulkan".to_string(),
                    pci_bus: String::new(),
                }],
                ..GpuInfo::default()
            },
            disk: DiskInfo::default(),
            network: NetworkInfo::default(),
            config: ConfigInfo::default(),
            macfuse: None,
        };
        let text = report.to_string();
        assert!(
            text.contains("## GPU Compute Adapters\n  [0] AMD Radeon 780M (Integrated, vulkan)\n"),
            "{text}"
        );
        report.gpu.adapters[0].pci_bus = "0000:7a:00.0".to_string();
        let text = report.to_string();
        assert!(
            text.contains("  [0] AMD Radeon 780M (Integrated, vulkan, pci 0000:7a:00.0)\n"),
            "the address, when the driver gives one (#487): {text}"
        );
        report.gpu.adapters.clear();
        let text = report.to_string();
        assert!(
            text.contains("## GPU Compute Adapters\n  (none found)\n"),
            "{text}"
        );
    }

    /// Render a report carrying only the given disk section.
    fn report_with_disk(disk: DiskInfo) -> String {
        SystemReport {
            xearthlayer_version: "test".to_string(),
            os: OsInfo::default(),
            hardware: HardwareInfo::default(),
            gpu: GpuInfo::default(),
            disk,
            network: NetworkInfo::default(),
            config: ConfigInfo::default(),
            macfuse: None,
        }
        .to_string()
    }

    #[test]
    fn disk_section_labels_a_measured_cache_size_as_used() {
        let mut disk = DiskInfo::default();
        disk.cache_dir_path = Some("/tmp/xel".to_string());
        disk.cache_dir_size = Some("1.5T".to_string());
        disk.cache_dir_available = Some("3.2 TB".to_string());
        let report = report_with_disk(disk);
        assert!(
            report.contains("Cache directory: /tmp/xel (1.5T used, 3.2 TB available)"),
            "{}",
            report
        );
    }

    #[test]
    fn disk_section_does_not_append_used_to_the_unmeasured_marker() {
        let mut disk = DiskInfo::default();
        disk.cache_dir_path = Some("/tmp/xel".to_string());
        disk.cache_dir_size = Some(UNMEASURED_SIZE.to_string());
        disk.cache_dir_available = Some("3.2 TB".to_string());
        let report = report_with_disk(disk);
        assert!(
            report.contains("Cache directory: /tmp/xel (size unmeasured, 3.2 TB available)"),
            "{}",
            report
        );
        assert!(!report.contains("unmeasured used"), "{}", report);
    }
}
