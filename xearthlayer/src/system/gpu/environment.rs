//! The process environment the GPU stack reads: no display server and no
//! implicit Vulkan layers (#358, #397). The tests that call these functions
//! live in `tests/process_environment.rs`, a process of their own.

/// The environment variables that name a display server.
const DISPLAY_VARIABLES: [&str; 2] = ["DISPLAY", "WAYLAND_DISPLAY"];

/// Remove the display server from this process's environment, so that no
/// library it loads tries to connect to one (#358).
///
/// XEarthLayer never presents to a display: the GPU is a compute device and
/// the adapters are chosen by `gpu.devices`, not by whichever GPU drives
/// the desktop. Parts of the Vulkan stack still open the display inside
/// `vkCreateInstance` and `vkEnumeratePhysicalDevices`, whatever backends
/// wgpu asks for: Mesa's `VK_LAYER_MESA_device_select` asks the display
/// server which GPU is the default (two connections), and the NVIDIA ICD
/// opens it once. When the connection is refused, libxcb writes the server's
/// reason ("Authorization required, but no authorization protocol
/// specified") with a raw `write(2)` on fd 2, past `tracing`, onto the
/// dashboard. #255 removed the GL probe for the same reason; this closes the
/// Vulkan path. With no display named there is nothing to connect to, and
/// enumeration is spared the round trips.
///
/// Call it before any other thread exists: the environment is process-wide
/// and C code reads it without a lock.
pub fn disown_display() {
    for name in DISPLAY_VARIABLES {
        std::env::remove_var(name);
    }
}

/// The Vulkan loader's variable that names layers it must not load.
const LAYERS_DISABLE_VARIABLE: &str = "VK_LOADER_LAYERS_DISABLE";

/// Keep the Vulkan loader from loading implicit layers into this process
/// (#397).
///
/// The loader injects every enabled implicit layer into any process that
/// creates a Vulkan instance, and XEarthLayer creates one whenever it
/// enumerates GPUs. Implicit layers are overlays and capture tools meant for
/// games (MangoHud, OBS vkcapture, gamescope's WSI layer, the Steam overlay)
/// and the vendors' device-ordering layers (Mesa's device select, NVIDIA's
/// Optimus). XEarthLayer is a headless compute process that selects its own
/// adapters by `gpu.devices`, so it needs none of them, and MangoHud,
/// enabled system-wide with `MANGOHUD=1`, aborted the process with a double
/// free in its own thread. On a hybrid Radeon 890M and RTX 5070 laptop the
/// adapters listed, and their order, are the same with implicit layers off.
///
/// A value the user has set is left alone, as `configure_allocator` defers to
/// the user's `MALLOC_*` settings (#227). Loaders older than 1.3.234 ignore
/// the variable. Call it before any other thread exists, like
/// [`disown_display`].
pub fn exclude_implicit_vulkan_layers() {
    let current = std::env::var_os(LAYERS_DISABLE_VARIABLE);
    if let Some(value) = implicit_layers_setting(current.as_deref()) {
        std::env::set_var(LAYERS_DISABLE_VARIABLE, value);
    }
}

/// What [`exclude_implicit_vulkan_layers`] sets `VK_LOADER_LAYERS_DISABLE`
/// to, given its current value: `~implicit~` (the loader's name for every
/// implicit layer) when the user has not set it, else nothing.
fn implicit_layers_setting(current: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    match current {
        Some(_) => None,
        None => Some("~implicit~"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `disown_display` and `exclude_implicit_vulkan_layers` change the
    // process environment, which other tests in this binary read through C
    // libraries while they run: their tests live in
    // `tests/process_environment.rs`, a process of their own (#397).

    #[test]
    fn implicit_layers_are_disabled_when_the_user_has_not_chosen() {
        assert_eq!(implicit_layers_setting(None), Some("~implicit~"));
    }

    #[test]
    fn a_users_own_layer_setting_is_left_alone() {
        // Including an empty value: the user set it, so it is theirs.
        for value in ["~all~", "VK_LAYER_KHRONOS_validation", ""] {
            assert_eq!(
                implicit_layers_setting(Some(std::ffi::OsStr::new(value))),
                None,
                "{value:?}"
            );
        }
    }
}
