//! `config upgrade` moves `texture.gpu_device` to `[gpu] devices` (#487),
//! run as a user runs it. HOME and every XDG_* variable point into a
//! temporary directory, so no real configuration is read or written.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `xearthlayer` with `args`, its home and every XDG directory under `home`.
fn xearthlayer(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xearthlayer"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("XDG_") {
            command.env_remove(&name);
        }
    }
    command
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .output()
        .expect("xearthlayer runs")
}

/// The configuration file `xearthlayer` uses in the scratch home.
fn config_path(home: &Path) -> PathBuf {
    let out = xearthlayer(home, &["config", "path"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

#[test]
fn config_upgrade_moves_the_gpu_setting_to_the_gpu_section() {
    let home = tempfile::tempdir().unwrap();
    let path = config_path(home.path());
    assert!(
        path.starts_with(home.path()),
        "{} is outside the scratch home",
        path.display()
    );
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "[general]\nlayout_version = 1\n\n[texture]\ncompressor = gpu\ngpu_device = discrete\n",
    )
    .unwrap();

    let out = xearthlayer(home.path(), &["config", "upgrade"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(!written.contains("gpu_device"), "{written}");
    // The preview shows what is written: the GPU chosen in 0.5.1, never the
    // default it replaces.
    assert!(!stdout.contains("gpu.devices = auto"), "{stdout}");
    if cfg!(target_os = "macos") {
        assert!(
            !written.contains("[gpu]"),
            "a Mac writes no [gpu] section: {written}"
        );
    } else {
        assert!(
            stdout.contains("texture.gpu_device = discrete is now gpu.devices = discrete"),
            "{stdout}"
        );
        assert!(
            written.contains("[gpu]") && written.contains("devices = discrete\n"),
            "{written}"
        );
        assert!(stdout.contains("+ gpu.devices = discrete"), "{stdout}");
    }
    let compressor = xearthlayer(home.path(), &["config", "get", "texture.compressor"]);
    assert_eq!(String::from_utf8_lossy(&compressor.stdout).trim(), "gpu");
}

/// `config upgrade` rewrites the whole file, so a setting it does not know
/// is not kept; it says so, and the backup keeps it.
#[test]
fn config_upgrade_says_unknown_settings_are_not_kept() {
    let home = tempfile::tempdir().unwrap();
    let path = config_path(home.path());
    assert!(
        path.starts_with(home.path()),
        "{} is outside the scratch home",
        path.display()
    );
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "[general]\nlayout_version = 1\nno_such_setting = 1\n",
    )
    .unwrap();

    let out = xearthlayer(home.path(), &["config", "upgrade"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("? general.no_such_setting"), "{stdout}");
    assert!(!stdout.contains("will be preserved"), "{stdout}");
    assert!(stdout.contains("not kept"), "{stdout}");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(!written.contains("no_such_setting"), "{written}");
}
