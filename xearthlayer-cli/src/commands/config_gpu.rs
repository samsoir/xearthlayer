//! `xearthlayer config gpu` (#487): which GPU X-Plane renders with, and
//! which GPUs XEarthLayer encodes on, asked as the setup wizard asks it
//! ([`super::gpu_choice`]) on the GPUs the `gpu-detect` preflight check
//! found, and saved. The X-Plane question starts on the GPU the file
//! names, and "Not sure" changes nothing. Without a terminal it prints the
//! GPUs and the settings. A Mac has one GPU, X-Plane's: nothing to choose.
//! Refused while `run` is active, as the package commands are: the session
//! holds the GPUs it planned.

use std::io::IsTerminal;
use std::path::Path;

use dialoguer::{theme::ColorfulTheme, Confirm};
use xearthlayer::config::{config_file_path, ConfigFile, ConfigKey};
use xearthlayer::preflight::BootstrapContext;
use xearthlayer::system::{xplane_gpu, CompressorKind, HardwareProfile};

use super::gpu_choice::{ask_gpus, gpu_question, EncodingChoice};
use crate::commands::packages::actions::RunActive;
use crate::error::CliError;

/// Run `config gpu`, at a terminal or not, on this platform.
pub fn run(ctx: &BootstrapContext) -> Result<(), CliError> {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    run_at(
        ctx,
        cfg!(target_os = "macos"),
        terminal,
        &config_file_path(),
        &xearthlayer::paths::lock_file(),
    )
}

/// [`run`] on a Mac (`apple`) or not, at a `terminal` or not, with the
/// configuration at `config_path` and `run`'s instance lock at `lock`.
fn run_at(
    ctx: &BootstrapContext,
    apple: bool,
    terminal: bool,
    config_path: &Path,
    lock: &Path,
) -> Result<(), CliError> {
    if apple {
        println!("macOS: X-Plane renders with the Mac's one GPU; there is no GPU to choose.");
        return Ok(());
    }
    refuse_while_running(lock)?;
    let hw = ctx
        .gpu_inventory()
        .ok_or_else(|| CliError::Config(crate::preflight::gpu::NOT_DETECTED.to_string()))?
        .profile()
        .clone();
    let config = super::common::load_config_from(config_path)?;
    for line in listing(&hw, &config) {
        println!("{line}");
    }
    if !terminal {
        println!("Run 'xearthlayer config gpu' at a terminal to choose.");
        return Ok(());
    }
    let Some(real) = gpu_question(&hw) else {
        println!("One GPU or none: X-Plane renders with it, and there is nothing to choose.");
        return Ok(());
    };
    println!();
    let theme = ColorfulTheme::default();
    let answer = ask_gpus(&theme, &hw, &real, &config.gpu.xplane_device)?;
    let current = config.texture.compressor;
    let offered_auto = answer
        .as_ref()
        .is_some_and(|choice| choice.compressor == CompressorKind::Auto)
        && current != CompressorKind::Auto;
    let switch_to_auto = offered_auto
        && Confirm::with_theme(&theme)
            .with_prompt(format!(
                "Encode with auto, on the CPU and the chosen GPUs? (no keeps texture.compressor = {current})"
            ))
            .default(true)
            .interact()
            .map_err(|e| CliError::Config(format!("Selection error: {e}")))?;
    if offered_auto && !switch_to_auto {
        println!("texture.compressor stays {current}.");
    }
    let updates = settings_to_save(current, answer.as_ref(), switch_to_auto);
    save_answer(config_path, lock, &updates, apple)?;
    for (key, value) in &updates {
        println!("Set {} = {}", key.name(), value);
    }
    Ok(())
}

/// Refuses while `run` is active, as the package commands do: the running
/// session holds the GPUs it planned.
fn refuse_while_running(lock: &Path) -> Result<(), CliError> {
    match xearthlayer::system::process::running_instance(lock) {
        Some(pid) => {
            let run = RunActive {
                pid,
                lock: lock.to_path_buf(),
            };
            Err(CliError::Config(run.refusal("choosing the GPUs")))
        }
        None => Ok(()),
    }
}

/// Saves the answer's `updates` to the configuration at `path`, as on a Mac
/// (`apple`) or not: "Nothing changed" when there are none ("Not sure"),
/// and refused, the file untouched, when `run` started while the user
/// answered.
fn save_answer(
    path: &Path,
    lock: &Path,
    updates: &[(ConfigKey, String)],
    apple: bool,
) -> Result<(), CliError> {
    if updates.is_empty() {
        println!("Nothing changed.");
        return Ok(());
    }
    refuse_while_running(lock)?;
    save_on(path, updates, apple)
}

/// The real GPUs (name, kind, PCI address), the three settings, and
/// X-Plane's GPU as XEarthLayer reads them.
fn listing(hw: &HardwareProfile, config: &ConfigFile) -> Vec<String> {
    let mut lines = vec!["GPUs:".to_string()];
    let real: Vec<String> = hw
        .adapters
        .iter()
        .filter(|a| a.kind.is_real_gpu())
        .map(|a| format!("  - {a}"))
        .collect();
    if real.is_empty() {
        lines.push("  (none found)".to_string());
    }
    lines.extend(real);
    let shown = |value: &str| {
        if value.is_empty() {
            "(not set)".to_string()
        } else {
            value.to_string()
        }
    };
    lines.push("Settings:".to_string());
    lines.push(format!(
        "  texture.compressor = {}",
        config.texture.compressor
    ));
    lines.push(format!(
        "  gpu.xplane_device = {}",
        shown(&config.gpu.xplane_device)
    ));
    lines.push(format!("  gpu.devices = {}", shown(&config.gpu.devices)));
    lines.push(format!(
        "X-Plane renders with {}",
        xplane_gpu(&hw.adapters, &config.gpu.xplane_device).describe(&hw.adapters)
    ));
    lines
}

/// What `config gpu` saves for `answer`, the compressor being `current`:
/// nothing for "Not sure" (`None`), which keeps every earlier choice
/// (Ruling 35); else X-Plane's GPU and the GPUs to encode on; `texture.compressor = auto`
/// when GPUs were chosen and the user accepted it (`switch_to_auto`);
/// `ispc` when none was chosen and `gpu` or `auto` would otherwise encode
/// on GPUs the user did not choose (`gpu.devices` cannot say "none");
/// else the compressor stays.
fn settings_to_save(
    current: CompressorKind,
    answer: Option<&EncodingChoice>,
    switch_to_auto: bool,
) -> Vec<(ConfigKey, String)> {
    let Some(choice) = answer else {
        return Vec::new();
    };
    let mut updates = vec![
        (ConfigKey::GpuXplaneDevice, choice.xplane_device.clone()),
        (ConfigKey::GpuDevices, choice.devices.clone()),
    ];
    let compressor = if choice.compressor == CompressorKind::Auto {
        switch_to_auto.then_some(CompressorKind::Auto)
    } else {
        current.is_scheduled().then_some(CompressorKind::Ispc)
    };
    if let Some(kind) = compressor.filter(|&kind| kind != current) {
        updates.push((ConfigKey::TextureCompressor, kind.to_string()));
    }
    updates
}

/// Saves `updates` to the configuration at `path`, every other setting
/// kept, as on a Mac (`apple`) or not.
fn save_on(path: &Path, updates: &[(ConfigKey, String)], apple: bool) -> Result<(), CliError> {
    let mut config = ConfigFile::load_from_on(path, apple)?;
    for (key, value) in updates {
        key.set_on(&mut config, value, apple)
            .map_err(|e| CliError::Config(e.to_string()))?;
    }
    config.save_to_on(path, apple)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use xearthlayer::system::{GpuAdapter, GpuInventory, GpuKind};

    fn addressed(name: &str, kind: GpuKind, pci_bus: &str) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: pci_bus.to_string(),
        }
    }

    fn twins() -> HardwareProfile {
        HardwareProfile::new(vec![
            addressed("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.0"),
            addressed("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:02:00.0"),
            addressed("AMD Radeon 890M", GpuKind::Integrated, "0000:c4:00.0"),
            addressed("llvmpipe (LLVM 17)", GpuKind::Cpu, ""),
        ])
    }

    /// The real GPUs with their kind and address, the three settings, and
    /// X-Plane's GPU as XEarthLayer reads it; never a software rasteriser.
    #[test]
    fn the_listing_shows_each_gpu_and_the_settings() {
        let mut config = ConfigFile::default();
        config.gpu.xplane_device = "pci:0000:01:00.0".to_string();
        assert_eq!(
            listing(&twins(), &config),
            vec![
                "GPUs:",
                "  - NVIDIA GeForce RTX 4090 (Discrete, vulkan, pci 0000:01:00.0)",
                "  - NVIDIA GeForce RTX 4090 (Discrete, vulkan, pci 0000:02:00.0)",
                "  - AMD Radeon 890M (Integrated, vulkan, pci 0000:c4:00.0)",
                "Settings:",
                "  texture.compressor = ispc",
                "  gpu.xplane_device = pci:0000:01:00.0",
                "  gpu.devices = auto",
                "X-Plane renders with NVIDIA GeForce RTX 4090 (0000:01:00.0)",
            ]
        );
        let unset = listing(&twins(), &ConfigFile::default());
        assert!(unset.contains(&"  gpu.xplane_device = (not set)".to_string()));
    }

    fn keys(updates: &[(ConfigKey, String)]) -> Vec<(&'static str, String)> {
        updates
            .iter()
            .map(|(key, value)| (key.name(), value.clone()))
            .collect()
    }

    /// X-Plane's GPU and XEarthLayer's are always saved; the compressor
    /// becomes `auto` when GPUs were chosen and the user accepts it, and
    /// `ispc` when none was and `gpu` or `auto` would otherwise encode on
    /// GPUs the user did not choose (#487).
    #[test]
    fn the_compressor_follows_the_choice() {
        let choice = |compressor: CompressorKind| EncodingChoice {
            compressor,
            xplane_device: "pci:0000:01:00.0".to_string(),
            devices: "auto".to_string(),
        };
        let gpus = (
            ("gpu.xplane_device", "pci:0000:01:00.0".to_string()),
            ("gpu.devices", "auto".to_string()),
        );
        let base = vec![gpus.0.clone(), gpus.1.clone()];
        let with = |compressor: &str| {
            let mut all = base.clone();
            all.push(("texture.compressor", compressor.to_string()));
            all
        };
        assert_eq!(
            keys(&settings_to_save(
                CompressorKind::Ispc,
                Some(&choice(CompressorKind::Auto)),
                true
            )),
            with("auto")
        );
        assert_eq!(
            keys(&settings_to_save(
                CompressorKind::Ispc,
                Some(&choice(CompressorKind::Auto)),
                false
            )),
            base,
            "kept ispc"
        );
        assert_eq!(
            keys(&settings_to_save(
                CompressorKind::Auto,
                Some(&choice(CompressorKind::Auto)),
                false
            )),
            base,
            "already auto"
        );
        assert_eq!(
            keys(&settings_to_save(
                CompressorKind::Auto,
                Some(&choice(CompressorKind::Ispc)),
                false
            )),
            with("ispc")
        );
        assert_eq!(
            keys(&settings_to_save(
                CompressorKind::Gpu,
                Some(&choice(CompressorKind::Ispc)),
                false
            )),
            with("ispc")
        );
        assert_eq!(
            keys(&settings_to_save(
                CompressorKind::Software,
                Some(&choice(CompressorKind::Ispc)),
                false
            )),
            base
        );
    }

    /// The choice is saved through the configuration keys, every other
    /// setting kept.
    #[test]
    fn the_choice_is_saved_and_the_rest_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, "[provider]\ntype = go2\n").unwrap();
        save_on(
            &path,
            &[
                (ConfigKey::GpuXplaneDevice, "pci:0000:01:00.0".to_string()),
                (ConfigKey::GpuDevices, "auto".to_string()),
                (ConfigKey::TextureCompressor, "auto".to_string()),
            ],
            false,
        )
        .unwrap();
        let config = ConfigFile::load_from_on(&path, false).unwrap();
        assert_eq!(config.gpu.xplane_device, "pci:0000:01:00.0");
        assert_eq!(config.gpu.devices, "auto");
        assert_eq!(config.texture.compressor, CompressorKind::Auto);
        assert_eq!(config.provider.provider_type, "go2");
    }

    fn ctx_with(hw: HardwareProfile) -> BootstrapContext {
        let mut ctx = BootstrapContext::new("config gpu", None);
        ctx.set_gpu_inventory(GpuInventory::described(hw));
        ctx
    }

    /// A Mac has nothing to choose: nothing is read or written.
    #[test]
    fn a_mac_has_nothing_to_choose() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.ini");
        let ctx = BootstrapContext::new("config gpu", None);
        assert!(run_at(&ctx, true, false, &absent, &dir.path().join("lock")).is_ok());
        assert!(!absent.exists());
    }

    /// Without a terminal it prints and saves nothing.
    #[test]
    fn without_a_terminal_nothing_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        let original = "[texture]\ncompressor = ispc\n";
        std::fs::write(&path, original).unwrap();
        run_at(
            &ctx_with(twins()),
            false,
            false,
            &path,
            &dir.path().join("lock"),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// Refused while `run` is active, naming the lock (#487): the running
    /// session holds the GPUs it planned.
    #[cfg(unix)]
    #[test]
    fn it_is_refused_while_run_is_active() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("xearthlayer.lock");
        std::fs::write(&lock, std::os::unix::process::parent_id().to_string()).unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, "").unwrap();
        let error = run_at(&ctx_with(twins()), false, true, &path, &lock)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("XEarthLayer is running") && error.contains("choosing the GPUs"),
            "{error}"
        );
    }

    /// Without the detected GPUs (a misordered registry) the check is named.
    #[test]
    fn without_the_detected_gpus_the_check_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, "").unwrap();
        let ctx = BootstrapContext::new("config gpu", None);
        let error = run_at(&ctx, false, false, &path, &dir.path().join("lock"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("gpu-detect"), "{error}");
    }

    /// A file `config gpu` must leave alone: X-Plane's GPU by address, a
    /// list of GPUs and `gpu`.
    const CHOSEN_BEFORE: &str = "[texture]\ncompressor = gpu\n\n[gpu]\n\
                                 xplane_device = pci:0000:01:00.0\n\
                                 devices = pci:0000:02:00.0\n";

    /// "Not sure" in `config gpu` saves nothing: what was chosen before
    /// stays, X-Plane's GPU, the GPUs to encode on and the compressor
    /// (#487, Ruling 35). Catches: Enter on the default erasing a correct
    /// answer.
    #[test]
    fn not_sure_writes_nothing() {
        for current in [
            CompressorKind::Gpu,
            CompressorKind::Auto,
            CompressorKind::Ispc,
        ] {
            assert!(
                settings_to_save(current, None, false).is_empty(),
                "{current}"
            );
            assert!(
                settings_to_save(current, None, true).is_empty(),
                "{current}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, CHOSEN_BEFORE).unwrap();
        save_answer(&path, &dir.path().join("lock"), &[], false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CHOSEN_BEFORE);
    }

    /// `run` started while the user answered: the save is refused as
    /// `config gpu` itself is, and the file is left as it was (#487).
    #[cfg(unix)]
    #[test]
    fn a_run_started_while_answering_is_refused_at_the_save() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("xearthlayer.lock");
        std::fs::write(&lock, std::os::unix::process::parent_id().to_string()).unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, CHOSEN_BEFORE).unwrap();
        let error = save_answer(
            &path,
            &lock,
            &[(ConfigKey::GpuDevices, "auto".to_string())],
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("XEarthLayer is running") && error.contains("choosing the GPUs"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CHOSEN_BEFORE);
    }

    /// A configuration that does not load is reported and left as it is,
    /// at a terminal too: nothing is asked or written (#401, #487).
    #[test]
    fn a_config_that_fails_to_load_is_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        let original = "[cache]\ndds_disk_ratio = 1.5\n";
        std::fs::write(&path, original).unwrap();
        let error = run_at(
            &ctx_with(twins()),
            false,
            true,
            &path,
            &dir.path().join("lock"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("could not be read"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}
